use crate::host;
use crate::proto::Rank;
use crate::space::HostDisks;
use serde::Deserialize;
use std::cmp::Reverse;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
pub(crate) struct Entry {
    pub(crate) id: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "vmDir")]
    pub(crate) vm_dir: PathBuf,
    #[serde(default)]
    project: Option<PathBuf>,
}

impl Entry {
    pub(crate) fn read(path: &Path) -> Option<Self> {
        serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
    }

    pub(crate) fn runs_session(&self) -> bool {
        self.name.is_empty()
    }

    fn resident(&self) -> Option<i64> {
        let pid = fs::read_to_string(self.vm_dir.join("qemu.pid")).ok()?;
        host::resident_bytes(pid.trim().parse().ok()?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Session,
    Auxiliary,
}

pub struct Peers {
    entry: PathBuf,
}

impl Peers {
    pub fn new(entry: PathBuf) -> Self {
        Peers { entry }
    }

    pub fn role(&self) -> Option<Role> {
        Entry::read(&self.entry).map(|entry| {
            if entry.runs_session() {
                Role::Session
            } else {
                Role::Auxiliary
            }
        })
    }

    pub fn runs_session(&self) -> bool {
        self.role() == Some(Role::Session)
    }

    pub fn vm_id(&self) -> Option<String> {
        Entry::read(&self.entry).map(|entry| entry.id)
    }

    pub fn disks(&self) -> HostDisks {
        Entry::read(&self.entry).map_or_else(HostDisks::default, |entry| {
            HostDisks::read(&entry.vm_dir, entry.project.as_deref())
        })
    }

    pub fn is_largest(&self) -> bool {
        self.rank().is_some_and(|rank| rank.position == 1)
    }

    fn running(&self) -> Option<Vec<Entry>> {
        Some(
            sessions(self.entry.parent()?)
                .ok()?
                .into_iter()
                .filter(|entry| entry.resident().is_some())
                .collect(),
        )
    }

    pub fn rank(&self) -> Option<Rank> {
        let me = Entry::read(&self.entry)?;
        let vms: Vec<(String, i64)> = self
            .running()?
            .into_iter()
            .filter_map(|entry| entry.resident().map(|resident| (entry.id, resident)))
            .collect();
        let ranked = ranking(&vms);
        let index = ranked.iter().position(|id| *id == me.id)?;
        Some(Rank {
            position: index + 1,
            of: ranked.len(),
        })
    }
}

pub(crate) fn sessions(registry: &Path) -> io::Result<Vec<Entry>> {
    Ok(fs::read_dir(registry)?
        .flatten()
        .filter(|file| file.path().extension().is_some_and(|e| e == "json"))
        .filter_map(|file| Entry::read(&file.path()))
        .filter(Entry::runs_session)
        .collect())
}

fn ranking(vms: &[(String, i64)]) -> Vec<&str> {
    let mut ranked: Vec<&(String, i64)> = vms.iter().collect();
    ranked.sort_by_key(|(id, resident)| (Reverse(*resident), id.as_str()));
    ranked.into_iter().map(|(id, _)| id.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vms(list: &[(&str, i64)]) -> Vec<(String, i64)> {
        list.iter()
            .map(|(id, rss)| (id.to_string(), *rss))
            .collect()
    }

    #[test]
    fn the_most_resident_vm_ranks_first() {
        assert_eq!(
            ranking(&vms(&[("a", 1), ("b", 3), ("c", 2)])),
            vec!["b", "c", "a"]
        );
    }

    #[test]
    fn a_tie_goes_to_the_lower_id() {
        assert_eq!(ranking(&vms(&[("b", 3), ("a", 3)])), vec!["a", "b"]);
    }

    fn registry() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "peers-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn register(registry: &Path, id: &str, name: &str, qemu: Option<u32>) -> PathBuf {
        let vm_dir = registry.join(format!("{id}.d"));
        fs::create_dir_all(&vm_dir).unwrap();
        if let Some(pid) = qemu {
            fs::write(vm_dir.join("qemu.pid"), format!("{pid}\n")).unwrap();
        }
        let entry = registry.join(format!("{id}.json"));
        let json = serde_json::json!({ "id": id, "name": name, "vmDir": vm_dir });
        fs::write(&entry, json.to_string()).unwrap();
        entry
    }

    #[test]
    fn auxiliaries_are_left_out() {
        let registry = registry();
        let me = register(&registry, "b", "", Some(std::process::id()));
        let auxiliary = register(&registry, "a", "build-server", Some(1));
        assert_eq!(
            Peers::new(me.clone()).rank(),
            Some(Rank { position: 1, of: 1 })
        );
        assert!(Peers::new(me).is_largest());
        assert!(!Peers::new(auxiliary).runs_session());
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn a_vm_has_no_role_until_the_launcher_has_written_its_entry() {
        let registry = registry();
        let entry = registry.join("a.json");
        fs::write(&entry, "").unwrap();
        assert_eq!(Peers::new(entry.clone()).role(), None);
        let written = register(&registry, "a", "", None);
        assert_eq!(written, entry);
        assert_eq!(Peers::new(entry).role(), Some(Role::Session));
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn a_vm_without_a_recorded_qemu_is_never_the_largest() {
        let registry = registry();
        let me = register(&registry, "a", "", None);
        assert!(!Peers::new(me).is_largest());
        fs::remove_dir_all(registry).unwrap();
    }
}
