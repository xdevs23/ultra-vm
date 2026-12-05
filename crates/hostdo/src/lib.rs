pub mod approval;
pub mod approval_socket;
pub mod askpass;
pub mod broker;
pub mod proto;
pub mod tty;

pub const PORT_VAR: &str = "ISOLATED_VM_HOSTDO_PORT";

pub const PORT_FILE: &str = "/run/isolated-vm-host/hostdo-port";

pub fn broker_port() -> Option<u32> {
    if let Some(port) = std::env::var(PORT_VAR).ok().and_then(|v| v.parse().ok()) {
        return Some(port);
    }
    std::fs::read_to_string(PORT_FILE)
        .ok()
        .and_then(|text| text.trim().parse().ok())
}
