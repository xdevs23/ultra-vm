// SPDX-License-Identifier: MIT

use std::error::Error;
use std::fs;
use std::io;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use vm_registry::retention::{EXIT_RECORD_FILE, GC_ROOT_FILE};

type TestResult = Result<(), Box<dyn Error>>;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Result<Self, io::Error> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let base = if fs::metadata("/proc/self")?.uid() == 0 {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = base.join(format!(
            "ivm-cli-retention-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
        ));
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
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
        if let Err(error) = fs::remove_dir_all(&self.0) {
            if error.kind() != io::ErrorKind::NotFound {
                eprintln!("failed to clean up {}: {error}", self.0.display());
            }
        }
    }
}

static EXEC_LOCK: Mutex<()> = Mutex::new(());

fn run_vm_logs_unprivileged(
    work_dir: &std::path::Path,
    args: &[&str],
) -> Result<std::process::Output, io::Error> {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_isolated-vm-logs"));
    if fs::metadata("/proc/self")?.uid() == 0 {
        let guard = EXEC_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let exec_copy = work_dir.join("isolated-vm-logs-bin");
        assert!(fs::copy(&bin, &exec_copy)? > 0);
        fs::set_permissions(&exec_copy, fs::Permissions::from_mode(0o755))?;
        let output = Command::new(&exec_copy).uid(65_534).args(args).output();
        drop(guard);
        output
    } else {
        Command::new(&bin).args(args).output()
    }
}

#[test]
fn partial_retain_failure_still_removes_gc_root_and_remaining_artifacts() -> TestResult {
    let root = TempRoot::new("partial-retain")?;
    fs::set_permissions(&root.0, fs::Permissions::from_mode(0o755))?;
    let vms = root.vms_dir()?;
    fs::set_permissions(&vms, fs::Permissions::from_mode(0o755))?;
    let vm_dir = vms.join("partial");
    fs::create_dir_all(&vm_dir)?;
    fs::set_permissions(&vm_dir, fs::Permissions::from_mode(0o777))?;

    let locked = vm_dir.join("locked");
    fs::create_dir_all(&locked)?;
    fs::write(locked.join("child"), "stuck")?;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555))?;

    let outside = root.0.join("store-target");
    fs::write(&outside, "store")?;
    symlink(&outside, vm_dir.join(GC_ROOT_FILE))?;
    fs::write(vm_dir.join("serial.log"), "crash\n")?;
    fs::write(vm_dir.join("store-rw.img"), "disk")?;

    let vm_dir_str = vm_dir.to_string_lossy();
    let output = run_vm_logs_unprivileged(
        &root.0,
        &[
            "retain",
            &vm_dir_str,
            "--vm-id",
            "partial",
            "--role",
            "project",
            "--reason",
            "qemu-exit",
        ],
    )?;

    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755))?;

    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("failed to remove"));
    assert!(fs::symlink_metadata(vm_dir.join(GC_ROOT_FILE)).is_err());
    assert!(!vm_dir.join("store-rw.img").exists());
    assert!(vm_dir.join("serial.log").exists());
    assert!(vm_dir.join(EXIT_RECORD_FILE).exists());
    assert!(locked.join("child").exists());
    assert!(outside.exists());
    Ok(())
}

#[test]
fn prune_continues_past_failing_directory() -> TestResult {
    let root = TempRoot::new("partial-prune")?;
    fs::set_permissions(&root.0, fs::Permissions::from_mode(0o755))?;
    let vms = root.vms_dir()?;
    fs::set_permissions(&vms, fs::Permissions::from_mode(0o777))?;

    let stuck = vms.join("aaa-stuck");
    let locked = stuck.join("locked");
    fs::create_dir_all(&locked)?;
    fs::write(locked.join("child"), "stuck")?;
    fs::write(stuck.join(EXIT_RECORD_FILE), "{\"exited_at_epoch\": 1}\n")?;
    fs::set_permissions(&stuck, fs::Permissions::from_mode(0o777))?;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555))?;

    let removable = vms.join("zzz-removable");
    fs::create_dir_all(&removable)?;
    fs::write(removable.join("serial.log"), "old\n")?;
    fs::write(
        removable.join(EXIT_RECORD_FILE),
        "{\"exited_at_epoch\": 1}\n",
    )?;
    fs::set_permissions(&removable, fs::Permissions::from_mode(0o777))?;

    let vms_str = vms.to_string_lossy();
    let output = run_vm_logs_unprivileged(&root.0, &["prune", &vms_str])?;

    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755))?;

    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("failed to remove"));
    assert!(stuck.exists());
    assert!(!removable.exists());
    Ok(())
}

#[test]
fn cli_rejects_unknown_reason_with_exit_code_two() -> TestResult {
    let output = Command::new(env!("CARGO_BIN_EXE_isolated-vm-logs"))
        .args([
            "retain",
            "/tmp/vms/abc",
            "--vm-id",
            "abc",
            "--reason",
            "bogus-reason",
        ])
        .output()?;
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid exit reason"));
    Ok(())
}
