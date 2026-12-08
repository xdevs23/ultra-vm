#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fs::{DirBuilder, Permissions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
struct RegistryEntry {
    id: String,
    launcher: String,
    project: String,
    #[serde(default)]
    name: String,
    pid: i32,
    #[serde(rename = "vmDir")]
    vm_dir: String,
    control: String,
    #[serde(rename = "voidportControl", default)]
    voidport_control: String,
    #[serde(rename = "fileServer", default)]
    file_server: String,
    #[serde(rename = "voidportNamespace", default)]
    voidport_namespace: String,
    #[serde(rename = "sshHost", default)]
    ssh_host: String,
    #[serde(rename = "vsockCid", default)]
    vsock_cid: u32,
}

impl RegistryEntry {
    fn label(&self) -> String {
        if self.name.is_empty() {
            format!("{} {}", self.launcher, self.project)
        } else {
            format!("auxiliary {}", self.name)
        }
    }
}

fn pid_alive(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let (_, after) = stat.rsplit_once(')')?;
            after.trim_start().chars().next()
        })
        .is_some_and(|state| state != 'Z' && state != 'X')
}

fn sweep_file_server() {
    let _ = Command::new("isolated-vm-file-server")
        .arg("sweep")
        .status();
}

fn remove_vm_dir(vm_dir: &Path) -> std::io::Result<()> {
    grant_owner_removal(vm_dir)?;
    std::fs::remove_dir_all(vm_dir)
}

fn grant_owner_removal(path: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    let owner_access = if metadata.is_dir() {
        0o700
    } else if metadata.is_file() {
        0o600
    } else {
        return Ok(());
    };
    let mode = metadata.permissions().mode();
    if mode & owner_access != owner_access {
        std::fs::set_permissions(path, Permissions::from_mode(mode | owner_access))?;
    }
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            grant_owner_removal(&entry?.path())?;
        }
    }
    Ok(())
}

fn scan_registry() -> Vec<RegistryEntry> {
    let dir = vm_registry::directory();
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    let mut swept_any = false;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(reg) = serde_json::from_str::<RegistryEntry>(&raw) else {
            continue;
        };
        if pid_alive(reg.pid) {
            out.push(reg);
        } else {
            let vm_dir = Path::new(&reg.vm_dir);
            let vm_dir_gone = vm_dir.parent() != Some(dir.as_path())
                || match remove_vm_dir(vm_dir) {
                    Ok(()) => true,
                    Err(e) if e.kind() == ErrorKind::NotFound => true,
                    Err(e) => {
                        eprintln!(
                            "isolated-vm-manager: cannot remove {} of the stopped VM {}, \
                             keeping its registry entry for the next sweep: {e}",
                            vm_dir.display(),
                            reg.id
                        );
                        false
                    }
                };
            if vm_dir_gone {
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => eprintln!(
                        "isolated-vm-manager: cannot remove the registry entry {}: {e}",
                        path.display()
                    ),
                }
            }
            swept_any = true;
        }
    }
    if swept_any {
        sweep_file_server();
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

struct Qmp {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Qmp {
    fn connect(path: &str) -> std::io::Result<Qmp> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let reader = BufReader::new(stream.try_clone()?);
        let mut qmp = Qmp { stream, reader };
        qmp.read_line_json()?;
        qmp.execute("qmp_capabilities", serde_json::json!({}))?;
        Ok(qmp)
    }

    fn read_line_json(&mut self) -> std::io::Result<serde_json::Value> {
        let mut line = String::new();
        self.reader.read_line(&mut line)?;
        serde_json::from_str(&line)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    fn execute(
        &mut self,
        cmd: &str,
        args: serde_json::Value,
    ) -> std::io::Result<serde_json::Value> {
        let msg = serde_json::json!({ "execute": cmd, "arguments": args });
        self.stream.write_all(msg.to_string().as_bytes())?;
        self.stream.write_all(b"\n")?;
        loop {
            let v = self.read_line_json()?;
            if v.get("event").is_some() {
                continue;
            }
            if let Some(err) = v.get("error") {
                return Err(std::io::Error::other(
                    err.get("desc")
                        .and_then(|d| d.as_str())
                        .unwrap_or("QMP error")
                        .to_string(),
                ));
            }
            if v.get("return").is_some() {
                return Ok(v["return"].clone());
            }
        }
    }
}

const GRANT_SLOTS: usize = 4;

fn hotplug_share(reg: &RegistryEntry, host_path: &str) -> Result<String, String> {
    if !Path::new(host_path).is_dir() {
        return Err(format!("{host_path} is not a directory on the host"));
    }

    let mut qmp = Qmp::connect(&reg.control).map_err(|e| format!("QMP connect: {e}"))?;
    let chardevs = qmp
        .execute("query-chardev", serde_json::json!({}))
        .map_err(|e| format!("query-chardev: {e}"))?;
    let used: HashSet<String> = chardevs
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.get("label").and_then(|l| l.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let slot = (0..GRANT_SLOTS)
        .find(|s| !used.contains(&format!("chr-grant{s}")))
        .ok_or_else(|| format!("all {GRANT_SLOTS} grant slots are in use"))?;
    let tag = format!("grant{slot}");
    let sock = format!("{}/{}.sock", reg.vm_dir, tag);
    let _ = std::fs::remove_file(&sock);

    let mut child = Command::new("virtiofsd")
        .args([
            "--socket-path",
            &sock,
            "--shared-dir",
            host_path,
            "--sandbox",
            "none",
            "--inode-file-handles=never",
            "--modcaps=-dac_override:-dac_read_search:-fowner:-setgid:-setuid:-mknod:-fsetid:-setfcap",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn virtiofsd: {e}"))?;

    let hotplug = (|| -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !Path::new(&sock).exists() {
            if Instant::now() > deadline {
                return Err("virtiofsd socket did not appear".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        qmp.execute(
            "chardev-add",
            serde_json::json!({
                "id": format!("chr-{tag}"),
                "backend": { "type": "socket", "data": {
                    "addr": { "type": "unix", "data": { "path": sock } },
                    "server": false,
                }},
            }),
        )
        .map_err(|e| format!("chardev-add: {e}"))?;
        qmp.execute(
            "device_add",
            serde_json::json!({
                "driver": "vhost-user-fs-pci",
                "id": format!("dev-{tag}"),
                "chardev": format!("chr-{tag}"),
                "tag": tag,
                "bus": tag,
            }),
        )
        .map(|_| ())
        .map_err(|e| format!("device_add: {e}"))
    })();

    match hotplug {
        Ok(()) => {
            std::mem::forget(child);
            Ok(tag)
        }
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&sock);
            Err(e)
        }
    }
}

fn guest_login(reg: &RegistryEntry) -> Result<Command, String> {
    if reg.vsock_cid == 0 || reg.ssh_host.is_empty() {
        return Err(format!(
            "{}: its registry entry names no vsock context id or ssh host, so this\n\
             VM predates the fields. Relaunch it to log in.",
            reg.id
        ));
    }
    let data = Path::new(&reg.vm_dir).join("data");
    let mut ssh = Command::new("ssh");
    ssh.arg("-i")
        .arg(data.join("ssh/id"))
        .args(["-o", "IdentitiesOnly=yes"])
        .args(["-o", "StrictHostKeyChecking=yes"])
        .args(["-o", "LogLevel=ERROR"])
        .arg("-o")
        .arg(format!(
            "UserKnownHostsFile={}",
            data.join("known_hosts").display()
        ))
        .arg("-o")
        .arg(format!(
            "ProxyCommand=socat - VSOCK-CONNECT:{}:22",
            reg.vsock_cid
        ))
        .arg(format!("root@{}", reg.ssh_host));
    Ok(ssh)
}

fn stop_vm(reg: &RegistryEntry) -> Result<(), String> {
    let mut qmp = Qmp::connect(&reg.control).map_err(|e| format!("QMP connect: {e}"))?;
    qmp.execute("system_powerdown", serde_json::json!({}))
        .map(|_| ())
        .map_err(|e| format!("system_powerdown: {e}"))
}

fn login_dir(tool: &str) -> Result<PathBuf, String> {
    let output = Command::new("isolated-vm-config")
        .args(["--label", "isolated-vm-manager", "--login-dir", tool])
        .stderr(std::process::Stdio::inherit())
        .output()
        .map_err(|e| format!("could not run isolated-vm-config: {e}"))?;
    let dir = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || dir.is_empty() {
        return Err(format!("no login directory for {tool}"));
    }
    Ok(PathBuf::from(dir))
}

fn setup_gh(gh_args: &[String]) -> Result<PathBuf, String> {
    let dir = login_dir("gh")?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .and_then(|()| std::fs::set_permissions(&dir, Permissions::from_mode(0o700)))
        .map_err(|e| format!("{}: {e}", dir.display()))?;

    let status = Command::new("gh")
        .args([
            "auth",
            "login",
            "--insecure-storage",
            "--git-protocol",
            "https",
        ])
        .args(gh_args)
        .env("GH_CONFIG_DIR", &dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "credential.helper")
        .env("GIT_CONFIG_VALUE_0", "!gh auth git-credential")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_ENTERPRISE_TOKEN")
        .env_remove("GITHUB_ENTERPRISE_TOKEN")
        .status()
        .map_err(|e| format!("could not run gh: {e}"))?;
    if !status.success() {
        return Err("gh auth login did not complete".into());
    }
    Ok(dir)
}

struct App {
    vms: Vec<RegistryEntry>,
    vm_state: ListState,
    status: String,
}

impl App {
    fn new() -> App {
        App {
            vms: Vec::new(),
            vm_state: ListState::default(),
            status: "j/k select · s stop VM · q quit — attach with: isolated-vm-attach <id>".into(),
        }
    }

    fn refresh(&mut self) {
        self.vms = scan_registry();
        if self.vm_state.selected().is_none() && !self.vms.is_empty() {
            self.vm_state.select(Some(0));
        }
    }
}

fn run_tui() -> std::io::Result<()> {
    let mut terminal = ratatui::init();
    let mut app = App::new();
    app.refresh();
    let mut last_refresh = Instant::now();

    let result = loop {
        if last_refresh.elapsed() > Duration::from_millis(1000) {
            app.refresh();
            last_refresh = Instant::now();
        }

        terminal.draw(|frame| {
            let [main, status_area] =
                Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(frame.area());

            let items: Vec<ListItem> = app
                .vms
                .iter()
                .map(|v| {
                    ListItem::new(vec![
                        Line::from(vec![
                            Span::styled(&v.id, Style::default().fg(Color::Cyan)),
                            Span::raw("  "),
                            Span::raw(v.label()),
                        ]),
                        Line::from(Span::styled(
                            format!("   pid {}  ·  isolated-vm-attach {}", v.pid, v.id),
                            Style::default().fg(Color::DarkGray),
                        )),
                    ])
                })
                .collect();
            let vm_list = List::new(items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(format!(" VMs ({}) ", app.vms.len()))
                        .border_style(Style::default().fg(Color::Cyan)),
                )
                .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
            frame.render_stateful_widget(vm_list, main, &mut app.vm_state);

            frame.render_widget(Paragraph::new(app.status.as_str()), status_area);
        })?;

        if event::poll(Duration::from_millis(200))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => break Ok(()),
                    KeyCode::Char('j') | KeyCode::Down => {
                        let len = app.vms.len();
                        if len > 0 {
                            let i = app.vm_state.selected().map_or(0, |i| (i + 1).min(len - 1));
                            app.vm_state.select(Some(i));
                        }
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        if let Some(i) = app.vm_state.selected() {
                            app.vm_state.select(Some(i.saturating_sub(1)));
                        }
                    }
                    KeyCode::Char('s') => {
                        if let Some(i) = app.vm_state.selected() {
                            if let Some(reg) = app.vms.get(i) {
                                app.status = match stop_vm(reg) {
                                    Ok(()) => format!("powerdown sent to {}", reg.id),
                                    Err(e) => format!("stop failed: {e}"),
                                };
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    };

    ratatui::restore();
    result
}

fn find_vm(spec: &str) -> Option<RegistryEntry> {
    scan_registry().into_iter().find(|v| {
        v.id == spec
            || v.id.starts_with(spec)
            || v.project == spec
            || (!v.name.is_empty() && v.name == spec)
    })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => {
            if let Err(e) = run_tui() {
                eprintln!("isolated-vm-manager: {e}");
                std::process::exit(1);
            }
        }
        Some("list") => {
            for vm in scan_registry() {
                let ssh = vm.ssh_host.clone();
                println!(
                    "{}\t{}\t(pid {})\t{}\tisolated-vm-attach {}\t{}\t{}",
                    vm.id,
                    vm.label(),
                    vm.pid,
                    ssh,
                    vm.id,
                    vm.voidport_control,
                    vm.voidport_namespace
                );
            }
        }
        Some("grant") => {
            let (Some(vm_spec), Some(path)) = (args.get(1), args.get(2)) else {
                eprintln!("usage: grant <vm-id|project> <host-path>");
                std::process::exit(2);
            };
            let Some(reg) = find_vm(vm_spec) else {
                eprintln!("no such VM: {vm_spec}");
                std::process::exit(1);
            };
            match hotplug_share(&reg, path) {
                Ok(tag) => println!(
                    "granted as virtiofs tag {tag}; in the VM: mkdir -p {path} && mount -t virtiofs {tag} {path}\n\
                     WARNING: that mount is expected to FAIL right now — the guest does not enumerate\n\
                     hot-plugged PCIe devices on the microvm machine type. Relaunch with\n\
                     ISOLATED_VM_MOUNTS={path} instead."
                ),
                Err(e) => {
                    eprintln!("grant failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Some("stop") => {
            let Some(vm_spec) = args.get(1) else {
                eprintln!("usage: stop <vm-id|project|auxiliary-name>");
                std::process::exit(2);
            };
            let Some(reg) = find_vm(vm_spec) else {
                eprintln!("no such VM: {vm_spec}");
                std::process::exit(1);
            };
            match stop_vm(&reg) {
                Ok(()) => println!("powerdown sent to {}", reg.id),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        Some("voidport-tui") => {
            let Some(vm_spec) = args.get(1) else {
                eprintln!("usage: voidport-tui <vm-id|project>");
                std::process::exit(2);
            };
            let Some(reg) = find_vm(vm_spec) else {
                eprintln!("no such VM: {vm_spec}");
                std::process::exit(1);
            };
            if reg.file_server.is_empty() {
                eprintln!(
                    "{}: its registry entry names no file server tool, so this VM predates\n\
                     the field. Relaunch it to attach.",
                    reg.id
                );
                std::process::exit(1);
            }
            if !Path::new(&reg.voidport_control).exists() {
                eprintln!(
                    "{}: no file server listening at {} — the VM may be shutting down",
                    reg.id, reg.voidport_control
                );
                std::process::exit(1);
            }
            let err = Command::new(&reg.file_server).arg("tui").exec();
            eprintln!("could not start the file server interface: {err}");
            std::process::exit(1);
        }
        Some("shell") => {
            let Some(vm_spec) = args.get(1) else {
                eprintln!("usage: shell <vm-id|project|auxiliary-name>");
                std::process::exit(2);
            };
            let Some(reg) = find_vm(vm_spec) else {
                eprintln!("no such VM: {vm_spec}");
                std::process::exit(1);
            };
            match guest_login(&reg) {
                Ok(mut ssh) => {
                    let err = ssh.exec();
                    eprintln!("could not start ssh: {err}");
                }
                Err(e) => eprintln!("{e}"),
            }
            std::process::exit(1);
        }
        Some("setup-gh") => match setup_gh(&args[1..]) {
            Ok(dir) => println!(
                "stored the gh login in {}\n\
                 VMs started from now on get it read-only; a VM already running gets it when it next starts.",
                dir.display()
            ),
            Err(e) => {
                eprintln!("setup-gh: {e}");
                std::process::exit(1);
            }
        },
        Some(other) => {
            eprintln!(
                "unknown subcommand: {other}\n\
                 usage: isolated-vm-manager [list|grant|stop|shell|voidport-tui|setup-gh [gh auth login options]]"
            );
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let path = std::env::temp_dir()
                .join(format!("isolated-vm-manager-{name}-{}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Scratch(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            if let Err(e) = remove_vm_dir(&self.0) {
                eprintln!("cannot remove the scratch {}: {e}", self.0.display());
            }
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    }

    fn lock(path: &Path, mode: u32) {
        std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    fn locked_vm_dir(scratch: &Scratch) -> (PathBuf, [PathBuf; 2]) {
        let vm_dir = scratch.0.join("vm");
        let package = vm_dir.join("nix-store").join("abc-pkg");
        let sub = package.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("data"), "built in the guest").unwrap();
        lock(&sub.join("data"), 0o444);
        lock(&sub, 0o000);
        lock(&package, 0o555);
        (vm_dir, [package, sub])
    }

    #[test]
    fn a_vm_dir_with_read_only_and_unreadable_directories_is_removed() {
        let scratch = Scratch::new("locked");
        let (vm_dir, _) = locked_vm_dir(&scratch);
        remove_vm_dir(&vm_dir).unwrap();
        assert!(std::fs::symlink_metadata(&vm_dir).is_err_and(|e| e.kind() == ErrorKind::NotFound));
    }

    #[test]
    fn granting_removal_gives_the_owner_full_access_to_every_directory() {
        let scratch = Scratch::new("granted");
        let (vm_dir, locked) = locked_vm_dir(&scratch);
        grant_owner_removal(&vm_dir).unwrap();
        for directory in &locked {
            assert_eq!(mode(directory) & 0o700, 0o700, "{}", directory.display());
        }
        assert_eq!(mode(&locked[1].join("data")), 0o644);
    }

    #[test]
    fn removing_a_vm_dir_leaves_the_targets_of_its_symlinks_alone() {
        let scratch = Scratch::new("symlinked");
        let outside_file = scratch.0.join("outside-file");
        std::fs::write(&outside_file, "host data").unwrap();
        lock(&outside_file, 0o444);
        let outside_dir = scratch.0.join("outside-dir");
        std::fs::create_dir(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("kept"), "host data").unwrap();
        lock(&outside_dir, 0o555);
        let store = scratch.0.join("vm").join("nix-store");
        std::fs::create_dir_all(&store).unwrap();
        std::os::unix::fs::symlink(&outside_file, store.join("file-link")).unwrap();
        std::os::unix::fs::symlink(&outside_dir, store.join("dir-link")).unwrap();

        remove_vm_dir(&scratch.0.join("vm")).unwrap();

        assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "host data");
        assert_eq!(mode(&outside_file), 0o444);
        assert_eq!(
            std::fs::read_to_string(outside_dir.join("kept")).unwrap(),
            "host data"
        );
        assert_eq!(mode(&outside_dir), 0o555);
    }
}
