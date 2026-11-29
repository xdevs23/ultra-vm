use serde::Deserialize;
use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use vm_auxiliary::manager::relays::Relays;
use vm_auxiliary::manager::screens::{self, Screens};
use vm_auxiliary::manager::ssh;
use vm_auxiliary::manager::Manager;
use vm_auxiliary::open_files;
use vm_auxiliary::{MANAGER_PORT, NAME_FILE, RELAY_SOCKET, SCREEN_PORT, TOKEN_FILE};
use vm_channel::{accept, frame, vsock};
use vm_log::log;

const MOUNTS_EVERY: Duration = Duration::from_secs(2);

const SCREEN_SEND_TIMEOUT: Duration = Duration::from_secs(2);

fn fail(message: String) -> ! {
    log!("isolated-vm-auxiliary-manager: {message}");
    std::process::exit(1);
}

fn outage(served: &'static str) -> impl FnMut(accept::Outage<'_>) {
    move |outage| log!("isolated-vm-auxiliary-manager: {served}: {outage}")
}

fn main() {
    if let Err(error) = open_files::raise_to_hard_limit() {
        log!("isolated-vm-auxiliary-manager: the limit on open files stays: {error}");
    }
    let name = fs::read_to_string(NAME_FILE)
        .map_err(|error| format!("{NAME_FILE}: {error}"))
        .and_then(|text| text.trim().parse())
        .unwrap_or_else(|error| fail(error));
    let token = fs::read_to_string(TOKEN_FILE)
        .map(|text| text.trim().to_owned())
        .unwrap_or_else(|error| fail(format!("{TOKEN_FILE}: {error}")));
    let sshd = ssh::Sshd::guest();
    let screens = Arc::new(Screens::new(sshd.authorized_keys.clone()));
    offer_to_screens(&screens, token);
    follow_mounts(&screens);
    let relays = Arc::new(Relays::default());
    open_relays_on_request(&relays);

    let listener = TcpListener::bind(("0.0.0.0", MANAGER_PORT))
        .unwrap_or_else(|error| fail(format!("port {MANAGER_PORT}: {error}")));
    let manager = Arc::new(Manager {
        name,
        sshd,
        screens,
        relays,
    });
    for peer in accept::connections(&listener, outage("connections")) {
        let manager = Arc::clone(&manager);
        thread::spawn(move || {
            if let Err(error) = manager.serve(peer) {
                log!("isolated-vm-auxiliary-manager: {error}");
            }
        });
    }
}

fn offer_to_screens(screens: &Arc<Screens>, token: String) {
    let listener = vsock::Listener::bind(SCREEN_PORT)
        .unwrap_or_else(|error| fail(format!("vsock port {SCREEN_PORT}: {error}")));
    let screens = Arc::clone(screens);
    thread::spawn(move || {
        for (mut screen, _) in accept::connections(&listener, outage("screens")) {
            let attached = screens::greet(&mut screen, &token)
                .and_then(|()| screen.set_send_timeout(SCREEN_SEND_TIMEOUT))
                .and_then(|()| Ok((screen.try_clone()?, screen)));
            match attached {
                Ok((writer, reader)) => screens.attach(Box::new(writer), reader),
                Err(error) => log!("isolated-vm-auxiliary-manager: a screen: {error}"),
            }
        }
    });
}

fn open_relays_on_request(relays: &Arc<Relays>) {
    let socket = Path::new(RELAY_SOCKET);
    let directory = socket.parent().expect("an absolute path");
    let listener = fs::create_dir_all(directory)
        .and_then(|()| fs::set_permissions(directory, fs::Permissions::from_mode(0o700)))
        .and_then(|()| match fs::remove_file(socket) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => UnixListener::bind(socket),
        })
        .unwrap_or_else(|error| fail(format!("{RELAY_SOCKET}: {error}")));
    let relays = Arc::clone(relays);
    thread::spawn(move || {
        for mut asker in accept::connections(&listener, outage("relay requests")) {
            let relay = relays.open().map_err(|error| error.to_string());
            let _ = frame::write_frame(&mut asker, &relay);
        }
    });
}

#[derive(Deserialize)]
struct Mounts {
    filesystems: Vec<Mount>,
}

#[derive(Deserialize)]
struct Mount {
    target: String,
}

fn follow_mounts(screens: &Arc<Screens>) {
    let screens = Arc::clone(screens);
    thread::spawn(move || loop {
        let mounted = Command::new("findmnt")
            .args(["--json", "--list", "--output", "TARGET"])
            .output()
            .ok()
            .and_then(|output| serde_json::from_slice::<Mounts>(&output.stdout).ok());
        if let Some(mounts) = mounted {
            screens.set_mounted(mounts.filesystems.into_iter().map(|m| m.target).collect());
        }
        thread::sleep(MOUNTS_EVERY);
    });
}
