mod app;
mod chain;
mod clipboard;
mod exit_log;
mod keys;
mod registry;
mod screens;
mod session;
mod terminal;

use app::App;
use exit_log::ExitLog;
use nix::sys::signal::{SigSet, Signal};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use registry::Vm;
use screens::approval::Approval;
use screens::auxiliary::Auxiliary;
use screens::session::SessionScreen;
use screens::{Detach, Exit, Screen};
use session::Session;
use std::io;
use terminal::Terminal;

fn main() {
    let Some(spec) = std::env::args().nth(1) else {
        eprintln!("usage: isolated-vm-attach <vm-id|project-path|auxiliary-name>");
        std::process::exit(2);
    };
    let vm = match registry::find(&spec) {
        Ok(vm) => vm,
        Err(vm_registry::MatchError::NotFound) => {
            eprintln!("isolated-vm-attach: no such VM: {spec}");
            std::process::exit(1);
        }
        Err(vm_registry::MatchError::Ambiguous(ids)) => {
            eprintln!(
                "isolated-vm-attach: '{spec}' matches multiple VMs: {}",
                ids.join(", ")
            );
            std::process::exit(1);
        }
    };
    let log = ExitLog::in_vm_dir(&vm.vm_dir);
    log.clone().record_panics();
    let (message, status) = match attach(&vm) {
        Ok(Exit::Detached(detach)) => (
            format!(
                "{}; {} keeps running (attach again with: isolated-vm-attach {})",
                detached(&detach),
                vm.what(),
                vm.handle()
            ),
            0,
        ),
        Ok(Exit::Ended) => (format!("the session in VM {} ended", vm.id), 0),
        Ok(Exit::Refused(reason)) => (format!("the VM refused the session: {reason}"), 1),
        Err(error) => (error.to_string(), 1),
    };
    eprintln!("isolated-vm-attach: {message}");
    log.record(&message);
    std::process::exit(status);
}

fn detached(detach: &Detach) -> String {
    match detach {
        Detach::Key => "detached".into(),
        Detach::Signal(signal) => format!("detached by {signal}"),
        Detach::InputClosed => "detached, the terminal closed".into(),
    }
}

fn attach(vm: &Vm) -> io::Result<Exit> {
    let mut signals = SigSet::empty();
    for signal in [
        Signal::SIGWINCH,
        Signal::SIGTERM,
        Signal::SIGHUP,
        Signal::SIGINT,
    ] {
        signals.add(signal);
    }
    signals.thread_block()?;
    let mut signal_fd = SignalFd::with_flags(&signals, SfdFlags::SFD_CLOEXEC)?;

    let terminal = Terminal::open()?;
    let size = terminal.size();
    let screens: Vec<Box<dyn Screen>> = if vm.name.is_empty() {
        vec![
            Box::new(SessionScreen::new(Session::connect(vm, size)?, size)),
            Box::new(Approval::new(&vm.vm_dir, vm.launcher.clone())?),
        ]
    } else {
        vec![Box::new(Auxiliary::new(vm)?)]
    };
    App::new(terminal, screens).run(&mut signal_fd)
}
