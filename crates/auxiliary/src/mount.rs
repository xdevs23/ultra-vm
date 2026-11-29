use crate::proto::{Mode, Mounted, Source};
use crate::service_manager::Manager;
use serde::Deserialize;
use std::ffi::OsString;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const STAGING: &str = "/run/isolated-vm-auxiliary/files";
const UNIT_PREFIX: &str = "isolated-vm-auxiliary-share-";
const APPEAR_WITHIN: Duration = Duration::from_secs(30);
const REACH_WITHIN: Duration = Duration::from_secs(5);

pub fn mount(source: &Source, path: &str, mode: Mode, peer: &str) -> Result<(), String> {
    let target = Path::new(path);
    if !target.is_absolute() || path.split('/').any(|part| part == "." || part == "..") {
        return Err(format!("{path} is not an absolute, normal path"));
    }
    if !fits(path, "") || !source.file.as_deref().is_none_or(|file| fits(file, "")) {
        return Err(format!(
            "{path} contains characters outside [A-Za-z0-9/._-], which a share cannot carry"
        ));
    }
    if peer.is_empty() || !fits(peer, "") {
        return Err(format!("{peer:?} cannot name the other end of a share"));
    }
    if !source.url.starts_with("voidport://") || !fits(&source.url, ":@[]") {
        return Err(format!("{} is not a voidport URL", source.url));
    }
    let manager = Manager::of_this_process();
    if source.file.is_some() && manager == Manager::User {
        return Err(format!(
            "{path} is a file, and only root can bind a file onto its path; share the \
             directory it is in"
        ));
    }
    reachable(source.server)?;
    let unit = unit_for(target)?;
    let _ = systemctl(["stop", unit.as_str()]);

    let voidport = executable("voidport")?;
    let mut command = manager.systemd_run();
    command
        .arg(format!("--unit={unit}"))
        .arg("--collect")
        .arg("--property=Restart=always")
        .arg("--property=RestartSec=2")
        .arg(format!(
            "--setenv=PATH={}",
            std::env::var("PATH").unwrap_or_default()
        ))
        .arg(format!("--description={}", description(path, peer)));

    let mountpoint = match &source.file {
        None => {
            std::fs::create_dir_all(target).map_err(|error| format!("{path}: {error}"))?;
            target.to_path_buf()
        }
        Some(file) => {
            let staging = PathBuf::from(format!("{STAGING}{path}"));
            std::fs::create_dir_all(&staging)
                .and_then(|()| {
                    if let Some(parent) = target.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    if !target.exists() {
                        std::fs::write(target, b"")?;
                    }
                    Ok(())
                })
                .map_err(|error| format!("{path}: {error}"))?;
            command
                .arg(format!(
                    "--property=ExecStartPost={} -c 'for _ in $$(seq 60); do \
                     findmnt -rn --mountpoint \"$$1\" >/dev/null && break; sleep 0.5; done; \
                     exec mount --bind \"$$1/$$2\" \"$$3\"' bind {} {file} {path}",
                    executable("sh")?.display(),
                    staging.display(),
                ))
                .arg(format!(
                    "--property=ExecStopPost=-{} {path}",
                    executable("umount")?.display()
                ));
            staging
        }
    };
    command.arg(format!(
        "--property=ExecStartPre=-{} -c 'findmnt -rn --mountpoint \"$$1\" >/dev/null \
         && exec \"$$0\" umount \"$$1\"' {} {}",
        executable("sh")?.display(),
        voidport.display(),
        mountpoint.display()
    ));
    command.arg(&voidport).arg("mount");
    if mode == Mode::Ro {
        command.arg("--read-only");
    }
    command.arg(&source.url).arg(&mountpoint);
    let status = command
        .status()
        .map_err(|error| format!("systemd-run: {error}"))?;
    if !status.success() {
        return Err(format!("systemd-run could not start {unit}"));
    }

    let started = Instant::now();
    while started.elapsed() < APPEAR_WITHIN {
        if mounted(target) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let _ = systemctl(["stop", unit.as_str()]);
    Err(format!(
        "{path} was not mounted within {} seconds: {}",
        APPEAR_WITHIN.as_secs(),
        last_lines(&unit)
    ))
}

pub fn unmount(path: &str, peer: &str) -> Result<(), String> {
    let target = Path::new(path);
    let unit = unit_for(target)?;
    let current = systemctl(["show", "--property=Description", "--value", unit.as_str()])?;
    if current.trim() != description(path, peer) {
        return Err(format!("{path} is not a share mounted with {peer}"));
    }
    systemctl(["stop", unit.as_str()])?;
    let staging = PathBuf::from(format!("{STAGING}{path}"));
    let client = if staging.is_dir() {
        if mounted(target) {
            run("umount", [target])?;
        }
        staging.as_path()
    } else {
        target
    };
    if mounted(client) {
        let voidport = executable("voidport")?;
        run(&voidport, [Path::new("umount"), client])?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct Unit {
    unit: String,
    description: String,
}

pub fn mounts(peer: &str) -> Result<Vec<Mounted>, String> {
    let listed = systemctl([
        "list-units",
        "--all",
        "--plain",
        "--output=json",
        &format!("{UNIT_PREFIX}*"),
    ])?;
    let units: Vec<Unit> =
        serde_json::from_str(&listed).map_err(|error| format!("systemctl list-units: {error}"))?;
    let mut mounts = Vec::new();
    for Unit {
        unit,
        description: described,
    } in units
    {
        let Some(escaped) = unit
            .strip_prefix(UNIT_PREFIX)
            .and_then(|rest| rest.strip_suffix(".service"))
        else {
            continue;
        };
        let path = run("systemd-escape", ["--unescape", "--path", escaped])?;
        let path = path.trim();
        if described == description(path, peer) {
            mounts.push(Mounted {
                path: path.to_owned(),
                mounted: mounted(Path::new(path)),
            });
        }
    }
    mounts.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(mounts)
}

fn description(path: &str, peer: &str) -> String {
    format!("auxiliary share {path} with {peer}")
}

fn fits(text: &str, extra: &str) -> bool {
    text.chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c) || extra.contains(c))
}

fn reachable(server: SocketAddr) -> Result<(), String> {
    TcpStream::connect_timeout(&server, REACH_WITHIN)
        .map(drop)
        .map_err(|error| {
            format!(
                "cannot reach the file server at {server} that serves this share: {error}. \
                 A firewall on that host has to let TCP port {} in",
                server.port()
            )
        })
}

fn mounted(path: &Path) -> bool {
    Command::new("findmnt")
        .args(["-rn", "--mountpoint"])
        .arg(path)
        .output()
        .is_ok_and(|output| output.status.success())
}

fn unit_for(path: &Path) -> Result<String, String> {
    let escaped = run("systemd-escape", [OsString::from("--path"), path.into()])?;
    Ok(format!("{UNIT_PREFIX}{}.service", escaped.trim()))
}

fn last_lines(unit: &str) -> String {
    output(Manager::of_this_process().journalctl().args([
        "-u",
        unit,
        "-n",
        "5",
        "--no-pager",
        "-o",
        "cat",
    ]))
    .map(|text| text.trim().replace('\n', "; "))
    .unwrap_or_default()
}

fn executable(name: &str) -> Result<PathBuf, String> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| format!("{name} is not on PATH"))
}

fn systemctl<I, S>(arguments: I) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    output(Manager::of_this_process().systemctl().args(arguments))
}

fn run<I, S>(program: impl AsRef<Path>, arguments: I) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    output(Command::new(program.as_ref()).args(arguments))
}

fn output(command: &mut Command) -> Result<String, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let output = command
        .output()
        .map_err(|error| format!("{program}: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_absolute_normal_paths_and_voidport_urls_are_mounted() {
        let source = Source {
            url: "voidport://192.0.2.1:9000/@ns/src".into(),
            server: "192.0.2.1:9000".parse().unwrap(),
            file: None,
        };
        for path in ["relative", "/a/../b", "/a/./b"] {
            assert!(mount(&source, path, Mode::Rw, "builder")
                .unwrap_err()
                .contains("absolute"));
        }
        let elsewhere = Source {
            url: "file:///etc".into(),
            server: "192.0.2.1:9000".parse().unwrap(),
            file: None,
        };
        assert!(mount(&elsewhere, "/src", Mode::Rw, "builder")
            .unwrap_err()
            .contains("voidport URL"));
        for peer in ["", "a b", "100%"] {
            assert!(mount(&source, "/src", Mode::Rw, peer)
                .unwrap_err()
                .contains("other end"));
        }
    }

    #[test]
    fn a_server_that_cannot_be_reached_is_named_with_its_port() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = closed.local_addr().unwrap();
        drop(closed);
        let error = reachable(server).unwrap_err();
        assert!(error.contains(&server.to_string()));
        assert!(error.contains(&format!("TCP port {}", server.port())));
    }
}
