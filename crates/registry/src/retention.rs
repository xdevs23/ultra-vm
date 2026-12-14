// SPDX-License-Identifier: MIT

use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const DEFAULT_RETENTION: Duration = Duration::from_hours(72);
pub const EXIT_RECORD_FILE: &str = "exited.json";
pub const GC_ROOT_FILE: &str = "gc-root";

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn write_allowed_values(
    f: &mut fmt::Formatter<'_>,
    values: impl IntoIterator<Item = &'static str>,
) -> fmt::Result {
    for (index, name) in values.into_iter().enumerate() {
        if index > 0 {
            f.write_str(", ")?;
        }
        f.write_str(name)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExitReason {
    QemuExit,
    VoidportKeeperExit,
    Terminated,
    BootFailed,
    Stopped,
    Swept,
    Exited,
}

impl ExitReason {
    const ALL: &[Self] = &[
        Self::QemuExit,
        Self::VoidportKeeperExit,
        Self::Terminated,
        Self::BootFailed,
        Self::Stopped,
        Self::Swept,
        Self::Exited,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::QemuExit => "qemu-exit",
            Self::VoidportKeeperExit => "voidport-keeper-exit",
            Self::Terminated => "terminated",
            Self::BootFailed => "boot-failed",
            Self::Stopped => "stopped",
            Self::Swept => "swept",
            Self::Exited => "exited",
        }
    }
}

impl fmt::Display for ExitReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseExitReasonError {
    value: String,
}

impl fmt::Display for ParseExitReasonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid exit reason '{}'; expected one of: ", self.value)?;
        write_allowed_values(f, ExitReason::ALL.iter().map(|reason| reason.as_str()))
    }
}

impl Error for ParseExitReasonError {}

impl FromStr for ExitReason {
    type Err = ParseExitReasonError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|reason| reason.as_str() == value)
            .ok_or_else(|| ParseExitReasonError {
                value: value.to_owned(),
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VmRole {
    Project,
    Auxiliary,
}

impl VmRole {
    const ALL: &[Self] = &[Self::Project, Self::Auxiliary];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Auxiliary => "auxiliary",
        }
    }
}

impl fmt::Display for VmRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseVmRoleError {
    value: String,
}

impl fmt::Display for ParseVmRoleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid VM role '{}'; expected one of: ", self.value)?;
        write_allowed_values(f, VmRole::ALL.iter().map(|role| role.as_str()))
    }
}

impl Error for ParseVmRoleError {}

impl FromStr for VmRole {
    type Err = ParseVmRoleError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|role| role.as_str() == value)
            .ok_or_else(|| ParseVmRoleError {
                value: value.to_owned(),
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitInfo {
    pub vm_id: String,
    pub project: Option<String>,
    pub role: Option<VmRole>,
    pub exit_status: Option<i32>,
    pub reason: ExitReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidVmDirReason {
    NotAbsolute,
    ContainsDotOrParentComponent,
    NotDirectChildOfVms,
    NotRegularDirectory,
}

impl fmt::Display for InvalidVmDirReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotAbsolute => "path is not absolute",
            Self::ContainsDotOrParentComponent => "path contains '.' or '..' component",
            Self::NotDirectChildOfVms => "path is not a direct child of a 'vms' directory",
            Self::NotRegularDirectory => "path is not a regular directory",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsOperation {
    ReadDir,
    ReadMetadata,
    RemoveFile,
    RemoveDir,
    RemoveGcRoot,
    WriteExitRecord,
    RenameExitRecord,
    RemoveTempFile,
}

impl fmt::Display for FsOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ReadDir => "read directory",
            Self::ReadMetadata => "read metadata",
            Self::RemoveFile => "remove file",
            Self::RemoveDir => "remove directory",
            Self::RemoveGcRoot => "remove gc-root",
            Self::WriteExitRecord => "write exit record",
            Self::RenameExitRecord => "rename exit record",
            Self::RemoveTempFile => "remove temporary exit record",
        })
    }
}

#[derive(Debug)]
pub struct EntryFailure {
    pub path: PathBuf,
    pub operation: FsOperation,
    pub source: io::Error,
}

impl fmt::Display for EntryFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "failed to {} '{}': {}",
            self.operation,
            self.path.display(),
            self.source
        )
    }
}

impl Error for EntryFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}

#[derive(Debug)]
pub enum RetentionError {
    InvalidVmDir {
        path: PathBuf,
        reason: InvalidVmDirReason,
    },
    InvalidVmsDir {
        path: PathBuf,
    },
    EmptyVmId,
    SerializeExitRecord {
        source: serde_json::Error,
    },
    Io {
        path: PathBuf,
        operation: FsOperation,
        source: io::Error,
    },
    TempCleanup {
        path: PathBuf,
        operation: FsOperation,
        source: io::Error,
        temp_path: PathBuf,
        cleanup_source: io::Error,
    },
    PartialFailure {
        failures: Vec<EntryFailure>,
    },
}

impl fmt::Display for RetentionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidVmDir { path, reason } => {
                write!(f, "refusing to touch '{}': {reason}", path.display())
            }
            Self::InvalidVmsDir { path } => {
                write!(
                    f,
                    "refusing to prune '{}': not a regular directory",
                    path.display()
                )
            }
            Self::EmptyVmId => f.write_str("vm_id must not be empty"),
            Self::SerializeExitRecord { source } => {
                write!(f, "failed to serialize exit record: {source}")
            }
            Self::Io {
                path,
                operation,
                source,
            } => write!(f, "failed to {operation} '{}': {source}", path.display()),
            Self::TempCleanup {
                path,
                operation,
                source,
                temp_path,
                cleanup_source,
            } => write!(
                f,
                "failed to {operation} '{}': {source}; additionally failed to remove temporary file '{}': {cleanup_source}",
                path.display(),
                temp_path.display()
            ),
            Self::PartialFailure { failures } => {
                write!(f, "{} filesystem operation(s) failed: ", failures.len())?;
                for (index, failure) in failures.iter().enumerate() {
                    if index > 0 {
                        f.write_str("; ")?;
                    }
                    write!(f, "{failure}")?;
                }
                Ok(())
            }
        }
    }
}

impl Error for RetentionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidVmDir { .. } | Self::InvalidVmsDir { .. } | Self::EmptyVmId => None,
            Self::SerializeExitRecord { source } => Some(source),
            Self::Io { source, .. } | Self::TempCleanup { source, .. } => Some(source),
            Self::PartialFailure { failures } => failures.first().map(|failure| &failure.source as &dyn Error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ExitRecord {
    exited_at_epoch: u64,
    exited_at: String,
    vm_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role: Option<VmRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exit_status: Option<i32>,
    reason: ExitReason,
}

#[derive(Debug, Deserialize)]
struct ExitTimestamp {
    exited_at_epoch: u64,
}

struct SweepState {
    has_retained_log: bool,
    existing_exit_record: bool,
    qemu_args_path: Option<PathBuf>,
}

fn sweep_vm_entries(
    vm_dir: &Path,
    entries: fs::ReadDir,
    failures: &mut Vec<EntryFailure>,
) -> SweepState {
    let mut state = SweepState {
        has_retained_log: false,
        existing_exit_record: false,
        qemu_args_path: None,
    };

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(source) => {
                failures.push(EntryFailure {
                    path: vm_dir.to_path_buf(),
                    operation: FsOperation::ReadDir,
                    source,
                });
                continue;
            }
        };
        let name = entry.file_name();
        if name == OsStr::new(GC_ROOT_FILE) {
            continue;
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(source) if source.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => {
                failures.push(EntryFailure {
                    path,
                    operation: FsOperation::ReadMetadata,
                    source,
                });
                continue;
            }
        };
        let file_type = meta.file_type();
        let is_non_empty_regular = file_type.is_file() && !file_type.is_symlink() && meta.len() > 0;

        if is_non_empty_regular && name == OsStr::new(EXIT_RECORD_FILE) {
            state.existing_exit_record = true;
            continue;
        }
        if is_non_empty_regular && Path::new(&name).extension() == Some(OsStr::new("log")) {
            state.has_retained_log = true;
            continue;
        }
        if is_non_empty_regular && name == OsStr::new("qemu-args") {
            state.qemu_args_path = Some(path);
            continue;
        }

        let is_dir = file_type.is_dir() && !file_type.is_symlink();
        if let Err(source) = remove_entry(&path, is_dir) {
            failures.push(EntryFailure {
                path,
                operation: if is_dir {
                    FsOperation::RemoveDir
                } else {
                    FsOperation::RemoveFile
                },
                source,
            });
        }
    }

    state
}

fn finish_empty_vm_dir(
    vm_dir: &Path,
    state: SweepState,
    failures: &mut Vec<EntryFailure>,
) -> Result<(), RetentionError> {
    if let Some(qemu_args) = state.qemu_args_path {
        if let Err(source) = unless_missing(fs::remove_file(&qemu_args)) {
            failures.push(EntryFailure {
                path: qemu_args,
                operation: FsOperation::RemoveFile,
                source,
            });
        }
    }
    if state.existing_exit_record {
        let exit_record = vm_dir.join(EXIT_RECORD_FILE);
        if let Err(source) = unless_missing(fs::remove_file(&exit_record)) {
            failures.push(EntryFailure {
                path: exit_record,
                operation: FsOperation::RemoveFile,
                source,
            });
        }
    }
    if !failures.is_empty() {
        return Err(RetentionError::PartialFailure {
            failures: std::mem::take(failures),
        });
    }
    unless_missing(fs::remove_dir_all(vm_dir)).map_err(|source| RetentionError::Io {
        path: vm_dir.to_path_buf(),
        operation: FsOperation::RemoveDir,
        source,
    })
}

/// Retain non-empty `*.log` files (and `qemu-args` alongside them) inside `vm_dir`,
/// remove all other runtime artifacts starting with `gc-root`, and record exit metadata
/// in `exited.json` if it does not already exist.
///
/// # Errors
///
/// Returns [`RetentionError`] when `vm_dir` fails validation, `info.vm_id` is empty,
/// or one or more filesystem operations fail.
pub fn retain_vm_logs(vm_dir: &Path, info: &ExitInfo) -> Result<(), RetentionError> {
    validate_vm_dir(vm_dir)?;
    if info.vm_id.is_empty() {
        return Err(RetentionError::EmptyVmId);
    }

    let dir_meta = match fs::symlink_metadata(vm_dir) {
        Ok(meta) => meta,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(RetentionError::Io {
                path: vm_dir.to_path_buf(),
                operation: FsOperation::ReadMetadata,
                source,
            });
        }
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Err(RetentionError::InvalidVmDir {
            path: vm_dir.to_path_buf(),
            reason: InvalidVmDirReason::NotRegularDirectory,
        });
    }

    let mut failures = Vec::new();
    let gc_root = vm_dir.join(GC_ROOT_FILE);
    if let Err(source) = remove_path_if_present(&gc_root) {
        failures.push(EntryFailure {
            path: gc_root,
            operation: FsOperation::RemoveGcRoot,
            source,
        });
    }

    let entries = match fs::read_dir(vm_dir) {
        Ok(entries) => entries,
        Err(source) => {
            failures.push(EntryFailure {
                path: vm_dir.to_path_buf(),
                operation: FsOperation::ReadDir,
                source,
            });
            return Err(RetentionError::PartialFailure { failures });
        }
    };

    let state = sweep_vm_entries(vm_dir, entries, &mut failures);
    if !state.has_retained_log {
        return finish_empty_vm_dir(vm_dir, state, &mut failures);
    }

    if !state.existing_exit_record {
        let record = build_exit_record(info, current_epoch_secs());
        let payload = encode_exit_record(&record)?;
        if let Err(error) = write_exit_record(vm_dir, &payload) {
            if failures.is_empty() {
                return Err(error);
            }
            push_write_error(&mut failures, error);
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(RetentionError::PartialFailure { failures })
    }
}

/// Remove retained VM log directories (and expired orphan directories) under `vms_dir`
/// whose exit or modification timestamp is at least `max_age` old.
///
/// # Errors
///
/// Returns [`RetentionError`] if `vms_dir` is not a regular directory or if one or more
/// entries fail to be inspected or removed.
pub fn prune_retained_vms(vms_dir: &Path, max_age: Duration) -> Result<usize, RetentionError> {
    prune_retained_vms_at(vms_dir, max_age, current_epoch_secs())
}

fn prune_candidate_dir(
    vms_dir: &Path,
    entry: &fs::DirEntry,
    max_age: Duration,
    now_epoch: u64,
    failures: &mut Vec<EntryFailure>,
) -> bool {
    let path = entry.path();
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return false,
        Err(source) => {
            failures.push(EntryFailure {
                path,
                operation: FsOperation::ReadMetadata,
                source,
            });
            return false;
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return false;
    }

    let mut registry_name = entry.file_name();
    registry_name.push(".json");
    if !path_is_absent(&vms_dir.join(registry_name)) {
        return false;
    }

    let exit_record = path.join(EXIT_RECORD_FILE);
    let (has_exit_record, recorded_epoch) = match fs::symlink_metadata(&exit_record) {
        Ok(exit_meta)
            if exit_meta.file_type().is_file() && !exit_meta.file_type().is_symlink() =>
        {
            (true, read_exited_at_epoch(&exit_record, &exit_meta))
        }
        Ok(_) => return false,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            (false, metadata_modified_epoch(&meta))
        }
        Err(source) => {
            failures.push(EntryFailure {
                path: exit_record,
                operation: FsOperation::ReadMetadata,
                source,
            });
            return false;
        }
    };

    let supervisor_pid = path.join("supervisor.pid");
    let qemu_pid = path.join("qemu.pid");
    let protected_by_pid = if has_exit_record {
        !path_is_absent(&supervisor_pid) || !path_is_absent(&qemu_pid)
    } else {
        pid_file_protects_vm(&supervisor_pid) || pid_file_protects_vm(&qemu_pid)
    };
    if protected_by_pid {
        return false;
    }

    let Some(recorded_epoch) = recorded_epoch else {
        return false;
    };
    if !is_expired(now_epoch, recorded_epoch, max_age) {
        return false;
    }

    let gc_root = path.join(GC_ROOT_FILE);
    if let Err(source) = remove_path_if_present(&gc_root) {
        failures.push(EntryFailure {
            path: gc_root,
            operation: FsOperation::RemoveGcRoot,
            source,
        });
    }

    match fs::remove_dir_all(&path) {
        Ok(()) => true,
        Err(source) if source.kind() == io::ErrorKind::NotFound => false,
        Err(source) => {
            failures.push(EntryFailure {
                path,
                operation: FsOperation::RemoveDir,
                source,
            });
            false
        }
    }
}

fn prune_retained_vms_at(
    vms_dir: &Path,
    max_age: Duration,
    now_epoch: u64,
) -> Result<usize, RetentionError> {
    let vms_meta = match fs::symlink_metadata(vms_dir) {
        Ok(meta) => meta,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(source) => {
            return Err(RetentionError::Io {
                path: vms_dir.to_path_buf(),
                operation: FsOperation::ReadMetadata,
                source,
            });
        }
    };
    if vms_meta.file_type().is_symlink() || !vms_meta.file_type().is_dir() {
        return Err(RetentionError::InvalidVmsDir {
            path: vms_dir.to_path_buf(),
        });
    }

    let entries = fs::read_dir(vms_dir).map_err(|source| RetentionError::Io {
        path: vms_dir.to_path_buf(),
        operation: FsOperation::ReadDir,
        source,
    })?;

    let mut pruned = 0usize;
    let mut failures = Vec::new();

    for entry in entries {
        match entry {
            Ok(entry) => {
                if prune_candidate_dir(vms_dir, &entry, max_age, now_epoch, &mut failures) {
                    pruned += 1;
                }
            }
            Err(source) => failures.push(EntryFailure {
                path: vms_dir.to_path_buf(),
                operation: FsOperation::ReadDir,
                source,
            }),
        }
    }

    if failures.is_empty() {
        Ok(pruned)
    } else {
        Err(RetentionError::PartialFailure { failures })
    }
}

fn has_dot_or_parent_segment(path: &Path) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .split(|&byte| byte == b'/')
        .any(|segment| segment == b"." || segment == b"..")
}

fn validate_vm_dir(vm_dir: &Path) -> Result<(), RetentionError> {
    if !vm_dir.is_absolute() {
        return Err(RetentionError::InvalidVmDir {
            path: vm_dir.to_path_buf(),
            reason: InvalidVmDirReason::NotAbsolute,
        });
    }
    if has_dot_or_parent_segment(vm_dir)
        || vm_dir
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err(RetentionError::InvalidVmDir {
            path: vm_dir.to_path_buf(),
            reason: InvalidVmDirReason::ContainsDotOrParentComponent,
        });
    }
    let mut components = vm_dir.components();
    let Some(Component::Normal(_)) = components.next_back() else {
        return Err(RetentionError::InvalidVmDir {
            path: vm_dir.to_path_buf(),
            reason: InvalidVmDirReason::NotDirectChildOfVms,
        });
    };
    let Some(Component::Normal(parent)) = components.next_back() else {
        return Err(RetentionError::InvalidVmDir {
            path: vm_dir.to_path_buf(),
            reason: InvalidVmDirReason::NotDirectChildOfVms,
        });
    };
    if parent != OsStr::new("vms") {
        return Err(RetentionError::InvalidVmDir {
            path: vm_dir.to_path_buf(),
            reason: InvalidVmDirReason::NotDirectChildOfVms,
        });
    }
    Ok(())
}

fn is_expired(now_epoch: u64, recorded_epoch: u64, max_age: Duration) -> bool {
    now_epoch
        .checked_sub(recorded_epoch)
        .is_some_and(|age| age >= max_age.as_secs())
}

fn path_is_absent(path: &Path) -> bool {
    matches!(
        fs::symlink_metadata(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound
    )
}

fn pid_file_protects_vm(path: &Path) -> bool {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return true;
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return true;
    };
    let Ok(pid) = raw.trim().parse::<u32>() else {
        return true;
    };
    if pid == 0 || !Path::new("/proc/self").exists() {
        return true;
    }
    Path::new("/proc").join(pid.to_string()).exists()
}

fn remove_path_if_present(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let is_dir = meta.file_type().is_dir() && !meta.file_type().is_symlink();
    remove_entry(path, is_dir)
}

fn remove_entry(path: &Path, is_dir: bool) -> io::Result<()> {
    if is_dir {
        unless_missing(fs::remove_dir_all(path))
    } else {
        unless_missing(fs::remove_file(path))
    }
}

fn unless_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn current_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn metadata_modified_epoch(meta: &fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
}

fn read_exited_at_epoch(exit_record: &Path, exit_meta: &fs::Metadata) -> Option<u64> {
    fs::read(exit_record)
        .ok()
        .and_then(|bytes| decode_exit_timestamp(&bytes).ok())
        .or_else(|| metadata_modified_epoch(exit_meta))
}

fn build_exit_record(info: &ExitInfo, epoch_secs: u64) -> ExitRecord {
    let timestamp = UNIX_EPOCH + Duration::from_secs(epoch_secs);
    let project = info.project.as_deref().filter(|value| !value.is_empty());
    ExitRecord {
        exited_at_epoch: epoch_secs,
        exited_at: humantime::format_rfc3339_seconds(timestamp).to_string(),
        vm_id: info.vm_id.clone(),
        project: project.map(str::to_owned),
        role: info.role,
        exit_status: info.exit_status,
        reason: info.reason,
    }
}

fn encode_exit_record(record: &ExitRecord) -> Result<Vec<u8>, RetentionError> {
    let mut bytes = serde_json::to_vec_pretty(record)
        .map_err(|source| RetentionError::SerializeExitRecord { source })?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn decode_exit_timestamp(bytes: &[u8]) -> Result<u64, serde_json::Error> {
    serde_json::from_slice::<ExitTimestamp>(bytes).map(|record| record.exited_at_epoch)
}

fn open_exclusive_temp_file(path: &Path) -> io::Result<fs::File> {
    let mut options = OpenOptions::new();
    let configured = options.write(true).create_new(true);
    #[cfg(unix)]
    let configured = {
        use std::os::unix::fs::OpenOptionsExt;
        configured.mode(0o600)
    };
    configured.open(path)
}

fn write_exit_record(vm_dir: &Path, payload: &[u8]) -> Result<(), RetentionError> {
    let target = vm_dir.join(EXIT_RECORD_FILE);
    let tmp = vm_dir.join(format!(
        ".{EXIT_RECORD_FILE}.{}.{}.tmp",
        std::process::id(),
        NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed),
    ));

    let write_result = open_exclusive_temp_file(&tmp).and_then(|mut file| {
        file.write_all(payload)?;
        file.flush()
    });
    if let Err(source) = write_result {
        return Err(cleanup_temp_file(
            &tmp,
            target,
            FsOperation::WriteExitRecord,
            source,
        ));
    }
    if let Err(source) = fs::rename(&tmp, &target) {
        return Err(cleanup_temp_file(
            &tmp,
            target,
            FsOperation::RenameExitRecord,
            source,
        ));
    }
    Ok(())
}

fn cleanup_temp_file(
    tmp: &Path,
    target: PathBuf,
    operation: FsOperation,
    source: io::Error,
) -> RetentionError {
    match fs::remove_file(tmp) {
        Ok(()) => RetentionError::Io {
            path: target,
            operation,
            source,
        },
        Err(cleanup_source) if cleanup_source.kind() == io::ErrorKind::NotFound => {
            RetentionError::Io {
                path: target,
                operation,
                source,
            }
        }
        Err(cleanup_source) => RetentionError::TempCleanup {
            path: target,
            operation,
            source,
            temp_path: tmp.to_path_buf(),
            cleanup_source,
        },
    }
}

fn push_write_error(failures: &mut Vec<EntryFailure>, error: RetentionError) {
    match error {
        RetentionError::Io {
            path,
            operation,
            source,
        } => failures.push(EntryFailure {
            path,
            operation,
            source,
        }),
        RetentionError::TempCleanup {
            path,
            operation,
            source,
            temp_path,
            cleanup_source,
        } => {
            failures.push(EntryFailure {
                path,
                operation,
                source,
            });
            failures.push(EntryFailure {
                path: temp_path,
                operation: FsOperation::RemoveTempFile,
                source: cleanup_source,
            });
        }
        RetentionError::PartialFailure {
            failures: mut more,
        } => failures.append(&mut more),
        RetentionError::InvalidVmDir { .. }
        | RetentionError::InvalidVmsDir { .. }
        | RetentionError::EmptyVmId
        | RetentionError::SerializeExitRecord { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::os::unix::net::UnixListener;

    type TestResult = Result<(), Box<dyn Error>>;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(label: &str) -> Result<Self, io::Error> {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "ivm-retention-{label}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
            ));
            unless_missing(fs::remove_dir_all(&dir))?;
            fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }

        fn vms_dir(&self) -> Result<PathBuf, io::Error> {
            let vms = self.0.join("vms");
            fs::create_dir_all(&vms)?;
            Ok(vms)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            if let Err(error) = unless_missing(fs::remove_dir_all(&self.0)) {
                eprintln!("failed to clean up {}: {error}", self.0.display());
            }
        }
    }

    fn sample_info(vm_id: &str) -> ExitInfo {
        ExitInfo {
            vm_id: vm_id.to_owned(),
            project: Some("/home/user/proj".to_owned()),
            role: Some(VmRole::Project),
            exit_status: Some(1),
            reason: ExitReason::QemuExit,
        }
    }

    #[test]
    fn exit_record_serializes_rfc3339_and_round_trips() -> TestResult {
        let info = ExitInfo {
            vm_id: "ab12".to_owned(),
            project: Some("/tmp/proj\"quote\\slash\nline\t\x07".to_owned()),
            role: Some(VmRole::Project),
            exit_status: Some(137),
            reason: ExitReason::QemuExit,
        };
        let epoch_record = build_exit_record(&info, 0);
        assert_eq!(epoch_record.exited_at, "1970-01-01T00:00:00Z");

        let leap_record = build_exit_record(&info, 951_827_696);
        assert_eq!(leap_record.exited_at, "2000-02-29T12:34:56Z");

        let record = build_exit_record(&info, 1_700_000_123);
        let encoded = encode_exit_record(&record)?;
        let decoded: ExitRecord = serde_json::from_slice(&encoded)?;
        assert_eq!(decoded, record);
        assert_eq!(decoded.exited_at, "2023-11-14T22:15:23Z");
        assert_eq!(decode_exit_timestamp(&encoded)?, 1_700_000_123);
        Ok(())
    }

    #[test]
    fn timestamp_decoder_rejects_invalid_json_and_non_integer_epochs() -> TestResult {
        assert!(decode_exit_timestamp(b"not json").is_err());
        assert!(decode_exit_timestamp(br#"{"exited_at_epoch": -5}"#).is_err());
        assert!(decode_exit_timestamp(br#"{"exited_at_epoch": 12.34}"#).is_err());
        assert!(decode_exit_timestamp(br#"{"reason": "qemu-exit"}"#).is_err());

        let reason_err = ExitReason::from_str("bogus")
            .err()
            .ok_or("expected parse error for ExitReason")?
            .to_string();
        for &reason in ExitReason::ALL {
            let text = reason.to_string();
            assert_eq!(serde_json::to_string(&reason)?, format!("\"{text}\""));
            assert_eq!(ExitReason::from_str(&text)?, reason);
            assert!(reason_err.contains(&text), "{reason_err} missing {text}");
        }

        let role_err = VmRole::from_str("bogus")
            .err()
            .ok_or("expected parse error for VmRole")?
            .to_string();
        for &role in VmRole::ALL {
            let text = role.to_string();
            assert_eq!(serde_json::to_string(&role)?, format!("\"{text}\""));
            assert_eq!(VmRole::from_str(&text)?, role);
            assert!(role_err.contains(&text), "{role_err} missing {text}");
        }
        Ok(())
    }

    #[test]
    fn retain_rejects_invalid_paths_and_empty_vm_id() -> TestResult {
        let root = TempRoot::new("reject-path")?;
        let info = sample_info("abc");

        let relative = Path::new("vms/abc");
        assert!(matches!(
            retain_vm_logs(relative, &info),
            Err(RetentionError::InvalidVmDir {
                reason: InvalidVmDirReason::NotAbsolute,
                ..
            })
        ));

        let outside = root.0.join("not-vms/abc");
        fs::create_dir_all(&outside)?;
        assert!(matches!(
            retain_vm_logs(&outside, &info),
            Err(RetentionError::InvalidVmDir {
                reason: InvalidVmDirReason::NotDirectChildOfVms,
                ..
            })
        ));
        assert!(outside.exists());

        let vms = root.vms_dir()?;
        let nested = vms.join("abc/nested");
        fs::create_dir_all(&nested)?;
        assert!(matches!(
            retain_vm_logs(&nested, &info),
            Err(RetentionError::InvalidVmDir {
                reason: InvalidVmDirReason::NotDirectChildOfVms,
                ..
            })
        ));

        let traversal = vms.join("abc/../abc");
        assert!(matches!(
            retain_vm_logs(&traversal, &info),
            Err(RetentionError::InvalidVmDir {
                reason: InvalidVmDirReason::ContainsDotOrParentComponent,
                ..
            })
        ));

        let dot_path = vms.join("./abc");
        assert!(matches!(
            retain_vm_logs(&dot_path, &info),
            Err(RetentionError::InvalidVmDir {
                reason: InvalidVmDirReason::ContainsDotOrParentComponent,
                ..
            })
        ));

        let empty_id_info = sample_info("");
        assert!(matches!(
            retain_vm_logs(&vms.join("abc"), &empty_id_info),
            Err(RetentionError::EmptyVmId)
        ));
        Ok(())
    }

    #[test]
    fn retain_succeeds_when_vm_dir_does_not_exist() -> TestResult {
        let root = TempRoot::new("missing")?;
        let missing = root.vms_dir()?.join("absent");
        retain_vm_logs(&missing, &sample_info("absent"))?;
        Ok(())
    }

    #[test]
    fn retain_refuses_symlinked_vm_dir_without_touching_target() -> TestResult {
        let root = TempRoot::new("symlink-vm-dir")?;
        let target = root.0.join("precious");
        fs::create_dir_all(&target)?;
        fs::write(target.join("keep.txt"), "precious")?;

        let vms = root.vms_dir()?;
        let link = vms.join("linked-vm");
        symlink(&target, &link)?;

        assert!(matches!(
            retain_vm_logs(&link, &sample_info("linked-vm")),
            Err(RetentionError::InvalidVmDir {
                reason: InvalidVmDirReason::NotRegularDirectory,
                ..
            })
        ));
        assert!(target.join("keep.txt").exists());
        Ok(())
    }

    #[test]
    fn retain_keeps_non_empty_logs_and_qemu_args_and_removes_everything_else() -> TestResult {
        let root = TempRoot::new("retain-logs")?;
        let vms = root.vms_dir()?;
        let vm_dir = vms.join("deadbeef");
        fs::create_dir_all(vm_dir.join("data/ssh"))?;
        fs::create_dir_all(vm_dir.join("hostdo"))?;
        fs::create_dir_all(vm_dir.join("dir.log"))?;

        let outside_file = root.0.join("outside.txt");
        fs::write(&outside_file, "do not delete")?;
        let outside_dir = root.0.join("outside-dir");
        fs::create_dir_all(&outside_dir)?;
        fs::write(outside_dir.join("child"), "keep")?;

        fs::write(vm_dir.join("serial.log"), "kernel panic\n")?;
        fs::write(vm_dir.join("supervise.log"), "reaping\n")?;
        fs::write(vm_dir.join("empty.log"), "")?;
        fs::write(vm_dir.join("qemu-args"), "-m\n1024M\n")?;
        fs::write(vm_dir.join("store-rw.img"), "disk")?;
        fs::write(vm_dir.join("supervisor.pid"), "1234\n")?;
        fs::write(vm_dir.join("qemu.pid"), "5678\n")?;
        fs::write(vm_dir.join("handed-off"), "")?;
        fs::write(vm_dir.join("qmp-in.json"), "{}")?;
        fs::write(vm_dir.join("gpu-render-node"), "/dev/dri/renderD128\n")?;
        fs::write(vm_dir.join("namespace-rules"), "rules")?;
        fs::write(vm_dir.join("store-rules"), "rules")?;
        fs::write(vm_dir.join("data/ssh/id"), "secret")?;
        fs::write(vm_dir.join("hostdo/ready"), "")?;

        symlink(&outside_file, vm_dir.join(GC_ROOT_FILE))?;
        symlink(&outside_file, vm_dir.join("symlink.log"))?;
        symlink(&outside_dir, vm_dir.join("linked-dir"))?;
        let listener = UnixListener::bind(vm_dir.join("control.socket"))?;
        drop(listener);

        retain_vm_logs(&vm_dir, &sample_info("deadbeef"))?;

        assert!(vm_dir.join("serial.log").exists());
        assert!(vm_dir.join("supervise.log").exists());
        assert!(vm_dir.join("qemu-args").exists());
        assert!(vm_dir.join(EXIT_RECORD_FILE).exists());

        for removed in [
            "empty.log",
            "symlink.log",
            "dir.log",
            GC_ROOT_FILE,
            "linked-dir",
            "store-rw.img",
            "data",
            "hostdo",
            "supervisor.pid",
            "qemu.pid",
            "handed-off",
            "qmp-in.json",
            "gpu-render-node",
            "namespace-rules",
            "store-rules",
            "control.socket",
        ] {
            assert!(
                fs::symlink_metadata(vm_dir.join(removed)).is_err(),
                "{removed} should have been removed"
            );
        }

        assert!(outside_file.exists());
        assert!(outside_dir.join("child").exists());

        let record_meta = fs::symlink_metadata(vm_dir.join(EXIT_RECORD_FILE))?;
        assert_eq!(record_meta.permissions().mode() & 0o777, 0o600);
        let record: ExitRecord = serde_json::from_slice(&fs::read(vm_dir.join(EXIT_RECORD_FILE))?)?;
        assert_eq!(record.vm_id, "deadbeef");
        assert_eq!(record.project.as_deref(), Some("/home/user/proj"));
        assert_eq!(record.role, Some(VmRole::Project));
        assert_eq!(record.exit_status, Some(1));
        assert_eq!(record.reason, ExitReason::QemuExit);
        Ok(())
    }

    #[test]
    fn retain_is_idempotent_and_preserves_existing_exit_record() -> TestResult {
        let root = TempRoot::new("idempotent")?;
        let vms = root.vms_dir()?;
        let vm_dir = vms.join("repeat");
        fs::create_dir_all(&vm_dir)?;
        fs::write(vm_dir.join("serial.log"), "crash\n")?;

        let original = build_exit_record(&sample_info("repeat"), 1_700_000_000);
        let original_bytes = encode_exit_record(&original)?;
        fs::write(vm_dir.join(EXIT_RECORD_FILE), &original_bytes)?;
        fs::write(vm_dir.join("stray.tmp"), "leftover")?;
        let outside = root.0.join("store-target");
        fs::write(&outside, "store")?;
        symlink(&outside, vm_dir.join(GC_ROOT_FILE))?;

        let second_info = ExitInfo {
            vm_id: "repeat".to_owned(),
            project: Some("/other".to_owned()),
            role: Some(VmRole::Auxiliary),
            exit_status: Some(99),
            reason: ExitReason::Swept,
        };
        retain_vm_logs(&vm_dir, &second_info)?;

        assert_eq!(fs::read(vm_dir.join(EXIT_RECORD_FILE))?, original_bytes);
        assert!(vm_dir.join("serial.log").exists());
        assert!(fs::symlink_metadata(vm_dir.join(GC_ROOT_FILE)).is_err());
        assert!(!vm_dir.join("stray.tmp").exists());
        assert!(outside.exists());
        Ok(())
    }

    #[test]
    fn retain_removes_vm_dir_when_no_non_empty_logs_exist() -> TestResult {
        let root = TempRoot::new("empty-logs")?;
        let vms = root.vms_dir()?;
        let vm_dir = vms.join("clean");
        fs::create_dir_all(vm_dir.join("data"))?;
        fs::write(vm_dir.join("serial.log"), "")?;
        fs::write(vm_dir.join("qemu-args"), "-m\n512M\n")?;
        fs::write(vm_dir.join("supervisor.pid"), "99\n")?;

        retain_vm_logs(&vm_dir, &sample_info("clean"))?;
        assert!(!vm_dir.exists());
        Ok(())
    }

    fn write_retained_dir(vms: &Path, name: &str, epoch_secs: u64) -> Result<PathBuf, Box<dyn Error>> {
        let dir = vms.join(name);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("serial.log"), "log\n")?;
        fs::write(
            dir.join(EXIT_RECORD_FILE),
            encode_exit_record(&build_exit_record(&sample_info(name), epoch_secs))?,
        )?;
        Ok(dir)
    }

    #[test]
    fn prune_enforces_three_day_boundary_and_protects_live_and_symlink_entries() -> TestResult {
        let root = TempRoot::new("prune-live")?;
        let vms = root.vms_dir()?;
        let three_days = DEFAULT_RETENTION.as_secs();
        let now = 2_000_000_000u64;

        let expired = write_retained_dir(&vms, "expired", now - three_days)?;
        let fresh = write_retained_dir(&vms, "fresh", now - three_days + 1)?;
        let with_registry = write_retained_dir(&vms, "live-reg", now - three_days - 100)?;
        fs::write(vms.join("live-reg.json"), "{}")?;
        let with_supervisor_pid = write_retained_dir(&vms, "live-sup", now - three_days - 100)?;
        fs::write(with_supervisor_pid.join("supervisor.pid"), "10\n")?;
        let with_qemu_pid = write_retained_dir(&vms, "live-qemu", now - three_days - 100)?;
        fs::write(with_qemu_pid.join("qemu.pid"), "20\n")?;

        let outside = root.0.join("outside-expired");
        fs::create_dir_all(&outside)?;
        fs::write(
            outside.join(EXIT_RECORD_FILE),
            encode_exit_record(&build_exit_record(
                &sample_info("outside"),
                now - three_days - 100,
            ))?,
        )?;
        symlink(&outside, vms.join("symlinked"))?;

        let symlinked_record = vms.join("symlinked-record");
        fs::create_dir_all(&symlinked_record)?;
        symlink(
            outside.join(EXIT_RECORD_FILE),
            symlinked_record.join(EXIT_RECORD_FILE),
        )?;

        assert_eq!(prune_retained_vms_at(&vms, DEFAULT_RETENTION, now)?, 1);
        assert!(!expired.exists());
        assert!(fresh.exists());
        assert!(with_registry.exists());
        assert!(with_supervisor_pid.exists());
        assert!(with_qemu_pid.exists());
        assert!(outside.exists());
        assert!(fs::symlink_metadata(vms.join("symlinked")).is_ok());
        assert!(symlinked_record.exists());

        assert_eq!(prune_retained_vms_at(&vms, DEFAULT_RETENTION, now + 1)?, 1);
        assert!(!fresh.exists());
        Ok(())
    }

    #[test]
    fn prune_handles_orphans_corrupt_records_and_backward_clock_jumps() -> TestResult {
        let root = TempRoot::new("prune-orphans")?;
        let vms = root.vms_dir()?;
        let three_days = DEFAULT_RETENTION.as_secs();

        let corrupt = vms.join("corrupt-old");
        fs::create_dir_all(&corrupt)?;
        fs::write(corrupt.join(EXIT_RECORD_FILE), "not valid json")?;
        let corrupt_mtime = metadata_modified_epoch(&fs::metadata(corrupt.join(EXIT_RECORD_FILE))?)
            .ok_or("missing corrupt mtime")?;

        let orphan = vms.join("orphan-no-record");
        fs::create_dir_all(&orphan)?;
        fs::write(orphan.join("serial.log"), "orphan log")?;
        let outside = root.0.join("orphan-store");
        fs::write(&outside, "store")?;
        symlink(&outside, orphan.join(GC_ROOT_FILE))?;
        let orphan_mtime =
            metadata_modified_epoch(&fs::metadata(&orphan)?).ok_or("missing orphan mtime")?;
        let now = corrupt_mtime.max(orphan_mtime) + three_days - 1;

        let future = write_retained_dir(&vms, "future-clock", now + 3_600)?;

        assert_eq!(prune_retained_vms_at(&vms, DEFAULT_RETENTION, now)?, 0);
        assert!(corrupt.exists());
        assert!(orphan.exists());
        assert!(future.exists());

        assert_eq!(prune_retained_vms_at(&vms, DEFAULT_RETENTION, now + 1)?, 2);
        assert!(!corrupt.exists());
        assert!(!orphan.exists());
        assert!(outside.exists());
        assert!(future.exists());

        assert_eq!(prune_retained_vms_at(&vms, Duration::ZERO, now + 1)?, 0);
        assert!(future.exists());
        Ok(())
    }

    #[test]
    fn prune_reclaims_expired_crashed_orphans_with_dead_pids_and_keeps_live_or_unparseable_ones()
    -> TestResult {
        let root = TempRoot::new("prune-crashed-orphans")?;
        let vms = root.vms_dir()?;
        let three_days = DEFAULT_RETENTION.as_secs();
        let dead_pid = u32::MAX;
        assert!(!Path::new("/proc").join(dead_pid.to_string()).exists());

        let dead_orphan = vms.join("crashed-orphan");
        fs::create_dir_all(&dead_orphan)?;
        fs::write(dead_orphan.join("supervisor.pid"), format!("{dead_pid}\n"))?;
        fs::write(dead_orphan.join("qemu.pid"), format!("{dead_pid}\n"))?;
        fs::write(dead_orphan.join("serial.log"), "boot panic\n")?;
        let outside = root.0.join("crashed-store");
        fs::write(&outside, "store")?;
        symlink(&outside, dead_orphan.join(GC_ROOT_FILE))?;

        let live_orphan = vms.join("live-pre-handoff");
        fs::create_dir_all(&live_orphan)?;
        fs::write(
            live_orphan.join("supervisor.pid"),
            format!("{}\n", std::process::id()),
        )?;

        let unparseable_orphan = vms.join("unparseable-pid");
        fs::create_dir_all(&unparseable_orphan)?;
        fs::write(unparseable_orphan.join("supervisor.pid"), "")?;

        let max_mtime = [&dead_orphan, &live_orphan, &unparseable_orphan]
            .iter()
            .filter_map(|dir| fs::metadata(dir).ok().and_then(|meta| metadata_modified_epoch(&meta)))
            .max()
            .ok_or("missing orphan directory mtime")?;

        assert_eq!(
            prune_retained_vms_at(&vms, DEFAULT_RETENTION, max_mtime + three_days - 1)?,
            0
        );
        assert!(dead_orphan.exists());
        assert!(live_orphan.exists());
        assert!(unparseable_orphan.exists());

        assert_eq!(
            prune_retained_vms_at(&vms, DEFAULT_RETENTION, max_mtime + three_days + 1)?,
            1
        );
        assert!(!dead_orphan.exists());
        assert!(outside.exists());
        assert!(live_orphan.exists());
        assert!(unparseable_orphan.exists());
        Ok(())
    }

    #[test]
    fn prune_returns_zero_when_vms_dir_is_missing() -> TestResult {
        let root = TempRoot::new("missing-vms")?;
        let missing = root.0.join("does-not-exist");
        assert_eq!(
            prune_retained_vms_at(&missing, DEFAULT_RETENTION, 1_000_000)?,
            0
        );
        Ok(())
    }
}
