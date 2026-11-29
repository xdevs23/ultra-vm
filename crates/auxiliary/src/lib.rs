pub mod broker;
pub mod client;
pub mod host;
pub mod manager;
pub mod mount;
pub mod name;
pub mod open_files;
pub mod place;
pub mod proto;
pub mod relay;
pub mod remote;
pub mod service_manager;
pub mod token;

pub const MANAGER_PORT: u16 = 7400;

pub const RUNTIME_DIR: &str = "/run/isolated-vm-host";

pub const NAME_FILE: &str = "/run/isolated-vm-host/auxiliary-name";

pub const SHARE_PORT_FILE: &str = "/run/isolated-vm-host/share-port";

pub const SCREEN_PORT: u32 = 7400;

pub const RELAY_SOCKET: &str = "/run/isolated-vm-auxiliary/relay.sock";

pub const TOKEN_FILE: &str = "/run/isolated-vm-host/session-token";
