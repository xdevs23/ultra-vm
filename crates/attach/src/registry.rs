use serde::Deserialize;
use std::fs;
use std::io;
use std::path::PathBuf;

#[derive(Debug, Deserialize)]
pub struct Vm {
    pub id: String,
    pub launcher: String,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "vmDir")]
    pub vm_dir: PathBuf,
    #[serde(rename = "vsockCid")]
    pub vsock_cid: u32,
    #[serde(rename = "fileServer", default)]
    pub file_server: Option<PathBuf>,
    #[serde(rename = "voidportNamespace", default)]
    pub voidport_namespace: String,
}

impl Vm {
    pub fn what(&self) -> &str {
        if self.name.is_empty() {
            &self.launcher
        } else {
            "the auxiliary"
        }
    }

    pub fn handle(&self) -> &str {
        if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        }
    }

    pub fn session_token(&self) -> io::Result<Vec<u8>> {
        let token = fs::read(self.vm_dir.join("data/session-token"))?;
        Ok(token.trim_ascii().to_vec())
    }
}

pub fn find(spec: &str) -> Result<Vm, vm_registry::MatchError> {
    let entries =
        fs::read_dir(vm_registry::directory()).map_err(|_| vm_registry::MatchError::NotFound)?;
    let vms = entries
        .flatten()
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
        })
        .filter_map(|entry| serde_json::from_slice::<Vm>(&fs::read(entry.path()).ok()?).ok());
    vm_registry::select(vms, spec, |vm| vm_registry::Identity {
        id: &vm.id,
        project: &vm.project,
        name: &vm.name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_registry_entry_when_project_is_omitted() {
        let raw = r#"{"id":"abcd1234","launcher":"uvr-vm","name":"","vmDir":"/tmp/vm","vsockCid":42}"#;
        let vm: Vm = serde_json::from_str(raw).expect("parse vm without project");
        assert_eq!(vm.id, "abcd1234");
        assert_eq!(vm.project, "");
        assert_eq!(vm.what(), "uvr-vm");
    }
}
