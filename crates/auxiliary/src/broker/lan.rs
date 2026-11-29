use super::voidport::Control;
use crate::name::Name;
use nix::sys::prctl;
use nix::sys::signal::Signal;
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const START_WITHIN: Duration = Duration::from_secs(10);

pub struct LanServer {
    control: Control,
    port: u16,
    namespaces: HashMap<Name, String>,
    _server: Child,
}

impl LanServer {
    pub fn start(directory: &Path, listen: SocketAddr) -> Result<Self, String> {
        let fail = |error: std::io::Error| format!("{}: {error}", directory.display());
        fs::create_dir_all(directory).map_err(fail)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(fail)?;
        let state = directory.join("state.toml");
        let _ = fs::remove_file(&state);
        let socket = directory.join("control.sock");
        let control = Control::new(&socket);
        let log = fs::File::create(directory.join("voidportd.log")).map_err(fail)?;
        let mut command = Command::new("voidportd");
        command
            .arg("--state")
            .arg(&state)
            .arg("--control-socket")
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(fail)?)
            .stderr(log);
        // SAFETY: only an async-signal-safe system call runs in the child.
        unsafe {
            command
                .pre_exec(|| prctl::set_pdeathsig(Signal::SIGTERM).map_err(std::io::Error::from));
        }
        let mut server = command
            .spawn()
            .map_err(|error| format!("voidportd: {error}"))?;

        let started = Instant::now();
        while !control.answers() {
            if let Ok(Some(status)) = server.try_wait() {
                return Err(format!(
                    "voidportd exited with {status}: {}",
                    tail(directory)
                ));
            }
            if started.elapsed() > START_WITHIN {
                let _ = server.kill();
                return Err(format!("voidportd did not start: {}", tail(directory)));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let port = control
            .listen(listen)
            .map_err(|error| format!("listening at {listen}: {error}"))?;
        Ok(Self {
            control,
            port,
            namespaces: HashMap::new(),
            _server: server,
        })
    }

    pub fn control(&self) -> &Control {
        &self.control
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn existing_namespace(&self, name: &Name) -> Option<&str> {
        self.namespaces.get(name).map(String::as_str)
    }

    pub fn namespace(
        &mut self,
        name: &Name,
        choose: impl FnOnce() -> Result<String, String>,
    ) -> Result<String, String> {
        if let Some(namespace) = self.namespaces.get(name) {
            return Ok(namespace.clone());
        }
        let namespace = choose()?;
        self.control.create_namespace(&namespace)?;
        self.namespaces.insert(name.clone(), namespace.clone());
        Ok(namespace)
    }
}

fn tail(directory: &Path) -> String {
    let log = fs::read_to_string(directory.join("voidportd.log")).unwrap_or_default();
    let lines: Vec<&str> = log.lines().collect();
    lines[lines.len().saturating_sub(5)..].join("; ")
}
