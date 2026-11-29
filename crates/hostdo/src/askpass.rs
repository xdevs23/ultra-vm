// SPDX-License-Identifier: MIT
use crate::approval::{self, Inbox, Pending, Prompt};
use std::{fs, io, io::Write, os::unix::fs::OpenOptionsExt, path::PathBuf, process::Command};

const CONTEXT: &str = "HOSTDO_ASKPASS_CONTEXT";

pub struct Context {
    path: PathBuf,
    prefix: String,
    inbox: Inbox,
}

impl Context {
    pub fn new(inbox: &Inbox, pending: &Pending) -> io::Result<Self> {
        let prefix = format!("{}-askpass-", pending.id);
        let path = inbox.dir().join(format!("{prefix}context"));
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        serde_json::to_writer(file, pending).map_err(io::Error::other)?;
        Ok(Self {
            path,
            prefix,
            inbox: inbox.clone(),
        })
    }

    pub fn configure(&self, command: &mut Command, helper: &std::path::Path) {
        command
            .env("SSH_ASKPASS", helper)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env(CONTEXT, &self.path);
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        self.inbox.withdraw_group(&self.prefix);
    }
}

pub fn run() -> io::Result<bool> {
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
    use nix::sys::signal::{SigSet, Signal};
    use nix::sys::signalfd::{SfdFlags, SignalFd};
    use std::os::fd::AsFd;

    let mut stopping = SigSet::empty();
    for signal in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP] {
        stopping.add(signal);
    }
    stopping.thread_block()?;
    let signals = SignalFd::with_flags(&stopping, SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK)?;
    let path = PathBuf::from(
        std::env::var_os(CONTEXT).ok_or_else(|| io::Error::other("no hostdo context"))?,
    );
    let mut pending: Pending =
        serde_json::from_slice(&fs::read(&path)?).map_err(io::Error::other)?;
    let inbox = Inbox::open(
        path.parent()
            .and_then(|p| p.parent())
            .ok_or_else(|| io::Error::other("invalid context"))?,
    )?;
    let watch = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)?;
    watch.add_watch(
        inbox.dir(),
        AddWatchFlags::IN_MOVED_TO | AddWatchFlags::IN_DELETE,
    )?;
    pending.id = format!("{}-askpass-{}", pending.id, approval::request_id(0));
    let text = approval::plain(
        &std::env::args_os()
            .nth(1)
            .unwrap_or_default()
            .to_string_lossy(),
    );
    let notification = std::env::var("SSH_ASKPASS_PROMPT").is_ok_and(|hint| hint == "none");
    pending.prompt = Some(if notification {
        Prompt::Notification(text)
    } else {
        Prompt::Input(text)
    });
    let _published = inbox.publish_prompt(&pending, &path)?;
    loop {
        if !path.exists() {
            return Ok(false);
        }
        if !notification {
            if let Some(answer) = inbox.response(&pending.id) {
                if let Some(answer) = answer {
                    writeln!(io::stdout(), "{answer}")?;
                    return Ok(true);
                }
                return Ok(false);
            }
        }
        let mut fds = [
            PollFd::new(watch.as_fd(), PollFlags::POLLIN),
            PollFd::new(signals.as_fd(), PollFlags::POLLIN),
        ];
        match poll(&mut fds, PollTimeout::NONE) {
            Err(nix::errno::Errno::EINTR) => continue,
            result => {
                result?;
            }
        }
        if fds[1].revents().is_some_and(|events| !events.is_empty()) {
            return Ok(false);
        }
        while matches!(watch.read_events(), Ok(events) if !events.is_empty()) {}
    }
}
