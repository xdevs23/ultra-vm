use isolated_vm_service::session::{CLIPBOARD_LIMIT, CLIPBOARD_TIMEOUT};
use nix::sys::signal::{killpg, Signal};
use nix::sys::wait::{waitid, Id, WaitPidFlag};
use nix::unistd::Pid;
use std::ffi::OsString;
use std::io::{ErrorKind, Read};
use std::os::unix::process::CommandExt;
use std::process::{ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

pub struct Clipboard {
    program: OsString,
    within: Duration,
}

impl Clipboard {
    pub fn new() -> Self {
        Self::with_program("wl-paste", CLIPBOARD_TIMEOUT)
    }

    pub fn with_program(program: impl Into<OsString>, within: Duration) -> Self {
        Self {
            program: program.into(),
            within,
        }
    }

    pub fn read(&self, argv: &[String]) -> (i32, Vec<u8>) {
        let spawned = Command::new(&self.program)
            .args(argv)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) if error.kind() == ErrorKind::NotFound => return (127, Vec::new()),
            Err(_) => return (1, Vec::new()),
        };
        let group = i32::try_from(child.id()).map(Pid::from_raw);
        let output = match (child.stdout.take(), group) {
            (Some(stdout), Ok(group)) => {
                let (ended, end) = mpsc::channel();
                thread::scope(|scope| {
                    scope.spawn(move || ended.send(output_at_exit(stdout, group)));
                    let output = end.recv_timeout(self.within).ok().flatten();
                    if output.is_none() {
                        let _already_gone = killpg(group, Signal::SIGKILL);
                    }
                    output
                })
            }
            _ => {
                let _already_gone = child.kill();
                None
            }
        };
        match (output, child.wait()) {
            (Some(output), Ok(status)) => (status.code().unwrap_or(1), output),
            _ => (1, Vec::new()),
        }
    }
}

fn output_at_exit(stdout: ChildStdout, program: Pid) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let limit = u64::try_from(CLIPBOARD_LIMIT).ok()?;
    stdout.take(limit + 1).read_to_end(&mut output).ok()?;
    if output.len() > CLIPBOARD_LIMIT {
        return None;
    }
    let left_unreaped = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT;
    waitid(Id::Pid(program), left_unreaped).ok()?;
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    struct FakeProgram {
        dir: PathBuf,
    }

    impl FakeProgram {
        fn new(name: &str, body: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            let status = Command::new("sh")
                .args([
                    "-c",
                    r#"printf '#!/bin/sh\n%s\n' "$1" > "$0" && chmod 755 "$0""#,
                ])
                .arg(dir.join("wl-paste"))
                .arg(body)
                .status()
                .unwrap();
            assert!(status.success());
            Self { dir }
        }

        fn clipboard(&self) -> Clipboard {
            self.clipboard_within(Duration::from_secs(30))
        }

        fn clipboard_within(&self, within: Duration) -> Clipboard {
            Clipboard::with_program(self.dir.join("wl-paste"), within)
        }
    }

    impl Drop for FakeProgram {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn the_program_runs_with_the_arguments_and_its_status_comes_back() {
        let program = FakeProgram::new("clipboard", r#"printf '%s|' "$@"; exit 3"#);
        let (exit, stdout) = program
            .clipboard()
            .read(&["--type".into(), "image/png".into()]);
        assert_eq!(exit, 3);
        assert_eq!(stdout, b"--type|image/png|");
    }

    #[test]
    fn output_over_the_limit_reads_as_an_empty_clipboard() {
        let program = FakeProgram::new("clipboard-limit", r#"head -c "$1" /dev/zero"#);
        let clipboard = program.clipboard();
        let at_limit = clipboard.read(&[CLIPBOARD_LIMIT.to_string()]);
        let over_limit = clipboard.read(&[(CLIPBOARD_LIMIT + 1).to_string()]);
        assert_eq!((at_limit.0, at_limit.1.len()), (0, CLIPBOARD_LIMIT));
        assert_eq!(over_limit, (1, Vec::new()));
    }

    #[test]
    fn a_desktop_without_the_program_answers_127() {
        let clipboard = Clipboard::with_program("/nonexistent/wl-paste", CLIPBOARD_TIMEOUT);
        assert_eq!(clipboard.read(&[]), (127, Vec::new()));
    }

    #[test]
    fn a_program_that_never_ends_is_stopped_and_reads_as_an_empty_clipboard() {
        let program = FakeProgram::new(
            "clipboard-hang",
            r#"echo $$ > "$0.pid"; printf partial; exec sleep 600"#,
        );
        let read = program
            .clipboard_within(Duration::from_millis(300))
            .read(&[]);
        assert_eq!(read, (1, Vec::new()));
        let pid = fs::read_to_string(program.dir.join("wl-paste.pid")).unwrap();
        assert!(!PathBuf::from("/proc").join(pid.trim()).exists());
    }
}
