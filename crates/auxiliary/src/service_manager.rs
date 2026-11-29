use nix::unistd::geteuid;
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Manager {
    System,
    User,
}

impl Manager {
    pub fn of_this_process() -> Self {
        if geteuid().is_root() {
            Self::System
        } else {
            Self::User
        }
    }

    pub fn systemctl(self) -> Command {
        self.command("systemctl")
    }

    pub fn systemd_run(self) -> Command {
        self.command("systemd-run")
    }

    pub fn journalctl(self) -> Command {
        self.command("journalctl")
    }

    fn command(self, program: &str) -> Command {
        let mut command = Command::new(program);
        if self == Self::User {
            command.arg("--user");
        }
        command
    }
}
