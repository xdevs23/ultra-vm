use crate::name::Name;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::io::{self, Write};
use std::process::{Command, Stdio};
use vm_channel::frame;

pub fn call<Q: Serialize, R: DeserializeOwned>(
    name: &Name,
    command: &str,
    request: &Q,
) -> Result<R, String> {
    let mut ssh = Command::new("ssh")
        .args(["-T", "-o", "BatchMode=yes", name.as_str()])
        .args(["isolated-vm-auxiliary", command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| format!("ssh: {error}"))?;
    let mut input = ssh.stdin.take().expect("piped above");
    frame::write_frame(&mut input, request).map_err(|error| format!("ssh {name}: {error}"))?;
    drop(input);
    let reply = frame::read_frame(ssh.stdout.as_mut().expect("piped above"));
    let status = ssh.wait().map_err(|error| format!("ssh: {error}"))?;
    reply.map_err(|error| format!("ssh {name} exited with {status}: {error}"))
}

pub fn answer<Q: DeserializeOwned, R: Serialize>(handle: impl FnOnce(Q) -> R) -> io::Result<()> {
    let request = frame::read_frame(&mut io::stdin().lock())?;
    let mut output = io::stdout().lock();
    frame::write_frame(&mut output, &handle(request))?;
    output.flush()
}
