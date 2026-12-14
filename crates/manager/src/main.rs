#![forbid(unsafe_code)]

mod stop;

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::fs::{DirBuilder, Permissions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::time::{Duration, Instant};

use isolated_vm_display_wire::broker_control::{decode_line, encode_line, MAX_LINE_LEN};
use isolated_vm_display_wire::policy::{ControlReply, ControlRequest, ControlStatus, DisplayPolicy};
use isolated_vm_service::qmp::Qmp;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use serde::Deserialize;
use stop::{stop_vm, StopOutcome};
use vm_registry::retention::{
    ExitInfo, ExitReason, RetentionError, VmRole, DEFAULT_RETENTION, GC_ROOT_FILE,
};

#[derive(Debug, Clone, Deserialize)]
struct RegistryEntry {
    id: String,
    launcher: String,
    #[serde(default)]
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
    #[serde(skip)]
    file: PathBuf,
}

impl RegistryEntry {
    fn label(&self) -> String {
        if !self.name.is_empty() {
            format!("auxiliary {}", self.name)
        } else if self.project.is_empty() {
            self.launcher.clone()
        } else {
            format!("{} {}", self.launcher, self.project)
        }
    }

    fn owned_vm_dir(&self, registry_dir: &Path) -> Option<&Path> {
        let vm_dir = Path::new(&self.vm_dir);
        (vm_dir.parent() == Some(registry_dir)).then_some(vm_dir)
    }

    fn role(&self) -> VmRole {
        if self.name.is_empty() {
            VmRole::Project
        } else {
            VmRole::Auxiliary
        }
    }

    fn exit_info(&self, reason: ExitReason) -> ExitInfo {
        ExitInfo {
            vm_id: self.id.clone(),
            project: (!self.project.is_empty()).then(|| self.project.clone()),
            role: Some(self.role()),
            exit_status: None,
            reason,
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

#[derive(Debug)]
enum ScanWarning {
    RemoveRegistry {
        path: PathBuf,
        source: std::io::Error,
    },
    RetainLogs {
        vm_id: String,
        source: RetentionError,
    },
    PruneLogs {
        source: RetentionError,
    },
}

impl fmt::Display for ScanWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScanWarning::RemoveRegistry { path, source } => {
                write!(f, "could not remove {}: {source}", path.display())
            }
            ScanWarning::RetainLogs { vm_id, source } => {
                write!(f, "could not retain logs for {vm_id}: {source}")
            }
            ScanWarning::PruneLogs { source } => {
                write!(f, "could not prune retained VM logs: {source}")
            }
        }
    }
}

impl Error for ScanWarning {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            ScanWarning::RemoveRegistry { source, .. } => Some(source),
            ScanWarning::RetainLogs { source, .. } | ScanWarning::PruneLogs { source } => {
                Some(source)
            }
        }
    }
}

struct ScanReport {
    vms: Vec<RegistryEntry>,
    warnings: Vec<ScanWarning>,
}

fn gc_root_is_absent(vm_dir: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(vm_dir.join(GC_ROOT_FILE)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

fn scan_registry_in(dir: &Path, sweep_files: impl FnOnce()) -> ScanReport {
    let mut out = Vec::new();
    let mut warnings = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return ScanReport { vms: out, warnings };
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
        let Ok(mut reg) = serde_json::from_str::<RegistryEntry>(&raw) else {
            continue;
        };
        if pid_alive(reg.pid) {
            reg.file = path;
            out.push(reg);
        } else {
            let mut may_remove_registry = true;
            if let Some(vm_dir) = reg.owned_vm_dir(dir) {
                if let Err(source) =
                    vm_registry::retention::retain_vm_logs(vm_dir, &reg.exit_info(ExitReason::Swept))
                {
                    warnings.push(ScanWarning::RetainLogs {
                        vm_id: reg.id.clone(),
                        source,
                    });
                    may_remove_registry = gc_root_is_absent(vm_dir);
                }
            }
            if may_remove_registry {
                if let Err(source) = std::fs::remove_file(&path) {
                    if source.kind() != std::io::ErrorKind::NotFound {
                        warnings.push(ScanWarning::RemoveRegistry { path, source });
                    }
                }
            }
            swept_any = true;
        }
    }
    if let Err(source) = vm_registry::retention::prune_retained_vms(dir, DEFAULT_RETENTION) {
        warnings.push(ScanWarning::PruneLogs { source });
    }
    if swept_any {
        sweep_files();
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    ScanReport { vms: out, warnings }
}

fn scan_registry() -> Vec<RegistryEntry> {
    let report = scan_registry_in(&vm_registry::directory(), sweep_file_server);
    for warning in &report.warnings {
        eprintln!("isolated-vm-manager: {warning}");
    }
    report.vms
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

fn describe_stop(id: &str, outcome: &StopOutcome) -> String {
    match outcome {
        StopOutcome::ShutdownRequested => format!("shutdown requested for {id}"),
        StopOutcome::ForceKilled(reason) => format!("force-killed unresponsive VM {id} ({reason})"),
    }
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
    last_warning: Option<String>,
}

impl App {
    fn new() -> App {
        App {
            vms: Vec::new(),
            vm_state: ListState::default(),
            status: "j/k select · s stop VM · q quit — attach with: isolated-vm-attach <id>".into(),
            last_warning: None,
        }
    }

    fn refresh(&mut self) {
        self.refresh_in(&vm_registry::directory(), sweep_file_server);
    }

    fn refresh_in(&mut self, dir: &Path, sweep_files: impl FnOnce()) {
        let report = scan_registry_in(dir, sweep_files);
        self.vms = report.vms;
        let warning = report.warnings.first().map(ToString::to_string);
        if warning != self.last_warning {
            if let Some(ref text) = warning {
                self.status = text.clone();
            }
            self.last_warning = warning;
        }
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
                                    Ok(report) => {
                                        let summary = describe_stop(&reg.id, &report.outcome);
                                        match report.prune_warning {
                                            Some(warning) => {
                                                format!("{summary}; prune warning: {warning}")
                                            }
                                            None => summary,
                                        }
                                    }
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

const DISPLAY_CONTROL_TIMEOUT: Duration = Duration::from_secs(5);

fn parse_display_request(action: Option<&str>) -> Result<ControlRequest, String> {
    match action {
        None | Some("status") => Ok(ControlRequest::Status),
        Some(raw) => DisplayPolicy::from_str(raw)
            .map(|policy| ControlRequest::Set { policy })
            .map_err(|e| format!("{e}: {raw}")),
    }
}

fn send_display_control(sock_path: &Path, request: ControlRequest) -> Result<ControlStatus, String> {
    let mut stream = UnixStream::connect(sock_path)
        .map_err(|e| format!("could not connect to {}: {e}", sock_path.display()))?;
    stream
        .set_read_timeout(Some(DISPLAY_CONTROL_TIMEOUT))
        .map_err(|e| format!("could not set socket read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(DISPLAY_CONTROL_TIMEOUT))
        .map_err(|e| format!("could not set socket write timeout: {e}"))?;

    let payload = encode_line(&request).map_err(|e| format!("could not encode request: {e}"))?;
    stream
        .write_all(&payload)
        .and_then(|()| stream.flush())
        .map_err(|e| format!("could not write request: {e}"))?;

    let mut line = Vec::new();
    let max_read = u64::try_from(MAX_LINE_LEN).unwrap_or(u64::MAX).saturating_add(1);
    let mut reader = BufReader::new(stream).take(max_read);
    reader
        .read_until(b'\n', &mut line)
        .map_err(|e| format!("could not read reply: {e}"))?;
    if line.is_empty() {
        return Err("display broker closed control socket without a reply".into());
    }
    if line.len() > MAX_LINE_LEN {
        return Err(format!("display broker reply exceeded {MAX_LINE_LEN} byte limit"));
    }

    match decode_line::<ControlReply>(&line).map_err(|e| format!("could not decode reply: {e}"))? {
        ControlReply::Status(status) => Ok(status),
        ControlReply::Error { message } => Err(message),
    }
}

fn format_display_status(status: ControlStatus) -> String {
    format!(
        "policy={} clients={} gpu_redeem={} security_context={}",
        status.policy, status.active_clients, status.has_gpu_redeem, status.security_context
    )
}

fn find_vm(spec: &str) -> Result<RegistryEntry, vm_registry::MatchError> {
    vm_registry::select(scan_registry(), spec, |vm| vm_registry::Identity {
        id: &vm.id,
        project: &vm.project,
        name: &vm.name,
    })
}

fn resolve_vm(spec: &str) -> RegistryEntry {
    match find_vm(spec) {
        Ok(reg) => reg,
        Err(vm_registry::MatchError::NotFound) => {
            eprintln!("no such VM: {spec}");
            std::process::exit(1);
        }
        Err(vm_registry::MatchError::Ambiguous(ids)) => {
            eprintln!("'{spec}' matches multiple VMs: {}", ids.join(", "));
            std::process::exit(1);
        }
    }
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
            let reg = resolve_vm(vm_spec);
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
            let reg = resolve_vm(vm_spec);
            match stop_vm(&reg) {
                Ok(report) => {
                    println!("{}", describe_stop(&reg.id, &report.outcome));
                    if let Some(warning) = report.prune_warning {
                        eprintln!("isolated-vm-manager: could not prune retained VM logs: {warning}");
                    }
                }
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
            let reg = resolve_vm(vm_spec);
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
            let reg = resolve_vm(vm_spec);
            match guest_login(&reg) {
                Ok(mut ssh) => {
                    let err = ssh.exec();
                    eprintln!("could not start ssh: {err}");
                }
                Err(e) => eprintln!("{e}"),
            }
            std::process::exit(1);
        }
        Some("display") => {
            let Some(vm_spec) = args.get(1) else {
                eprintln!("usage: display <vm-id|project> [status|off|ask|on|hide]");
                std::process::exit(2);
            };
            if args.len() > 3 {
                eprintln!("usage: display <vm-id|project> [status|off|ask|on|hide]");
                std::process::exit(2);
            }
            let request = match parse_display_request(args.get(2).map(String::as_str)) {
                Ok(req) => req,
                Err(e) => {
                    eprintln!("{e}\nusage: display <vm-id|project> [status|off|ask|on|hide]");
                    std::process::exit(2);
                }
            };
            let reg = resolve_vm(vm_spec);
            let sock = Path::new(&reg.vm_dir).join("display-control.sock");
            match send_display_control(&sock, request) {
                Ok(status) => println!("{}", format_display_status(status)),
                Err(e) => {
                    eprintln!("display failed: {e}");
                    std::process::exit(1);
                }
            }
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
                 usage: isolated-vm-manager [list|grant|stop|shell|display|voidport-tui|setup-gh [gh auth login options]]"
            );
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn parse_display_request_accepts_status_and_policies() {
        assert_eq!(parse_display_request(None), Ok(ControlRequest::Status));
        assert_eq!(
            parse_display_request(Some("status")),
            Ok(ControlRequest::Status)
        );
        assert_eq!(
            parse_display_request(Some("off")),
            Ok(ControlRequest::Set {
                policy: DisplayPolicy::Off
            })
        );
        assert_eq!(
            parse_display_request(Some("ask")),
            Ok(ControlRequest::Set {
                policy: DisplayPolicy::Ask
            })
        );
        assert_eq!(
            parse_display_request(Some("on")),
            Ok(ControlRequest::Set {
                policy: DisplayPolicy::On
            })
        );
        assert_eq!(
            parse_display_request(Some("hide")),
            Ok(ControlRequest::Set {
                policy: DisplayPolicy::Hide
            })
        );
        assert!(parse_display_request(Some("bogus")).is_err());
    }

    #[test]
    fn send_display_control_round_trips_status_and_error() {
        let dir = std::env::temp_dir().join(format!("ivm-mgr-display-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("display-control.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = std::thread::spawn(move || {
            for expected_err in [false, true] {
                let (mut conn, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut line = Vec::new();
                reader.read_until(b'\n', &mut line).unwrap();
                let req: ControlRequest = decode_line(&line).unwrap();
                let reply = if expected_err {
                    ControlReply::Error {
                        message: "denied".into(),
                    }
                } else {
                    let policy = match req {
                        ControlRequest::Status => DisplayPolicy::Ask,
                        ControlRequest::Set { policy } => policy,
                    };
                    ControlReply::Status(ControlStatus {
                        policy,
                        active_clients: 2,
                        has_gpu_redeem: true,
                        security_context: false,
                    })
                };
                conn.write_all(&encode_line(&reply).unwrap()).unwrap();
            }
        });

        let status = send_display_control(
            &sock,
            ControlRequest::Set {
                policy: DisplayPolicy::Hide,
            },
        )
        .unwrap();
        assert_eq!(
            format_display_status(status),
            "policy=hide clients=2 gpu_redeem=true security_context=false"
        );

        let err = send_display_control(&sock, ControlRequest::Status).unwrap_err();
        assert_eq!(err, "denied");

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sample_entry(project: &str, name: &str) -> RegistryEntry {
        RegistryEntry {
            id: "abcd1234".into(),
            launcher: "isolated-vm".into(),
            project: project.into(),
            name: name.into(),
            pid: 1,
            vm_dir: "/tmp/vms/abcd1234".into(),
            control: "/tmp/vms/abcd1234/control.socket".into(),
            voidport_control: String::new(),
            file_server: String::new(),
            voidport_namespace: String::new(),
            ssh_host: String::new(),
            vsock_cid: 42,
            file: PathBuf::from("/tmp/vms/abcd1234.json"),
        }
    }

    #[test]
    fn label_omits_trailing_space_when_project_is_empty() {
        assert_eq!(sample_entry("", "").label(), "isolated-vm");
        assert_eq!(
            sample_entry("/srv/app", "").label(),
            "isolated-vm /srv/app"
        );
        assert_eq!(sample_entry("", "builder").label(), "auxiliary builder");
    }

    #[test]
    fn deserializes_registry_entry_when_project_is_omitted() {
        let raw = r#"{"id":"abcd1234","launcher":"uvr-vm","name":"","pid":1,"vmDir":"/tmp/vms/abcd1234","control":"/tmp/vms/abcd1234/control.socket"}"#;
        let entry: RegistryEntry = serde_json::from_str(raw).expect("parse entry without project");
        assert_eq!(entry.project, "");
        assert_eq!(entry.label(), "uvr-vm");
    }

    #[test]
    fn scan_registry_retains_dead_vm_logs_removes_empty_dead_vms_and_prunes_expired() {
        let root = std::env::temp_dir().join(format!("ivm-mgr-scan-{}", std::process::id()));
        if root.exists() {
            std::fs::remove_dir_all(&root).unwrap();
        }
        let vms = root.join("vms");
        std::fs::create_dir_all(&vms).unwrap();

        let logged_dir = vms.join("deadlog");
        std::fs::create_dir_all(logged_dir.join("data")).unwrap();
        std::fs::write(logged_dir.join("serial.log"), "oom\n").unwrap();
        std::fs::write(logged_dir.join("qemu-args"), "-m\n1024M\n").unwrap();
        std::fs::write(logged_dir.join("store-rw.img"), "disk").unwrap();
        std::fs::write(
            vms.join("deadlog.json"),
            serde_json::json!({
                "id": "deadlog",
                "launcher": "isolated-vm",
                "project": "/tmp/app",
                "name": "",
                "pid": 0,
                "vmDir": logged_dir,
                "control": logged_dir.join("control.socket"),
            })
            .to_string(),
        )
        .unwrap();

        let empty_dir = vms.join("deadempty");
        std::fs::create_dir_all(empty_dir.join("data")).unwrap();
        std::fs::write(empty_dir.join("serial.log"), "").unwrap();
        std::fs::write(
            vms.join("deadempty.json"),
            serde_json::json!({
                "id": "deadempty",
                "launcher": "isolated-vm",
                "project": "/tmp/empty",
                "name": "",
                "pid": 0,
                "vmDir": empty_dir,
                "control": empty_dir.join("control.socket"),
            })
            .to_string(),
        )
        .unwrap();

        let live_dir = vms.join("livevm");
        std::fs::create_dir_all(&live_dir).unwrap();
        std::fs::write(
            vms.join("livevm.json"),
            serde_json::json!({
                "id": "livevm",
                "launcher": "isolated-vm",
                "project": "/tmp/live",
                "name": "",
                "pid": std::process::id(),
                "vmDir": live_dir,
                "control": live_dir.join("control.socket"),
            })
            .to_string(),
        )
        .unwrap();

        let expired_dir = vms.join("expired");
        std::fs::create_dir_all(&expired_dir).unwrap();
        std::fs::write(expired_dir.join("serial.log"), "ancient\n").unwrap();
        std::fs::write(
            expired_dir.join(vm_registry::retention::EXIT_RECORD_FILE),
            "{\"exited_at_epoch\": 1}\n",
        )
        .unwrap();

        let mut swept = false;
        let report = scan_registry_in(&vms, || swept = true);
        assert!(swept);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(report.vms.len(), 1);
        assert_eq!(report.vms[0].id, "livevm");

        assert!(!vms.join("deadlog.json").exists());
        assert!(logged_dir.join("serial.log").exists());
        assert!(logged_dir.join("qemu-args").exists());
        assert!(!logged_dir.join("data").exists());
        assert!(!logged_dir.join("store-rw.img").exists());
        let record: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(logged_dir.join(vm_registry::retention::EXIT_RECORD_FILE))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(record["vm_id"], "deadlog");
        assert_eq!(record["project"], "/tmp/app");
        assert_eq!(record["role"], "project");
        assert_eq!(record["reason"], "swept");

        assert!(!vms.join("deadempty.json").exists());
        assert!(!empty_dir.exists());
        assert!(!expired_dir.exists());
        assert!(live_dir.exists());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn app_refresh_does_not_overwrite_status_with_repeated_identical_warning() {
        let root = std::env::temp_dir().join(format!("ivm-mgr-tui-warn-{}", std::process::id()));
        if root.exists() {
            std::fs::remove_dir_all(&root).unwrap();
        }
        std::fs::create_dir_all(&root).unwrap();
        let vms = root.join("vms");
        std::fs::create_dir_all(&vms).unwrap();

        let bad_dir = vms.join("not-regular");
        std::fs::write(&bad_dir, "file").unwrap();
        let bad_reg = vms.join("not-regular.json");
        std::fs::write(
            &bad_reg,
            serde_json::json!({
                "id": "not-regular",
                "launcher": "isolated-vm",
                "project": "/tmp/bad",
                "name": "",
                "pid": 0,
                "vmDir": bad_dir,
                "control": bad_dir.join("control.socket"),
            })
            .to_string(),
        )
        .unwrap();

        let mut app = App::new();
        let mut sweeps = 0usize;
        app.refresh_in(&vms, || sweeps += 1);
        assert!(app.status.contains("could not retain logs for not-regular"));
        assert_eq!(sweeps, 1);

        app.status = "shutdown requested for abc".into();
        app.refresh_in(&vms, || sweeps += 1);
        assert_eq!(app.status, "shutdown requested for abc");
        assert_eq!(sweeps, 2);

        std::fs::remove_dir_all(&root).unwrap();
    }
}
