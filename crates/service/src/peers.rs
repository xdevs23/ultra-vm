use crate::host;
use crate::proto::Rank;
use crate::space::HostDisks;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const STOPPABLE: &str = "stoppable.json";

#[derive(Serialize, Deserialize)]
struct Stoppable {
    resident: i64,
}

#[derive(Deserialize)]
struct Entry {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "vmDir")]
    vm_dir: PathBuf,
    #[serde(default)]
    project: Option<PathBuf>,
}

impl Entry {
    fn read(path: &Path) -> Option<Self> {
        serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
    }

    fn runs_session(&self) -> bool {
        self.name.is_empty()
    }

    fn resident(&self) -> Option<i64> {
        let pid = fs::read_to_string(self.vm_dir.join("qemu.pid")).ok()?;
        host::resident_bytes(pid.trim().parse().ok()?)
    }

    fn largest_stoppable(&self) -> Option<i64> {
        let text = fs::read_to_string(self.vm_dir.join(STOPPABLE)).ok()?;
        serde_json::from_str::<Stoppable>(&text)
            .ok()
            .map(|stoppable| stoppable.resident)
    }
}

pub struct Peers {
    entry: PathBuf,
}

impl Peers {
    pub fn new(entry: PathBuf) -> Self {
        Peers { entry }
    }

    pub fn runs_session(&self) -> bool {
        Entry::read(&self.entry).is_some_and(|entry| entry.runs_session())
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
        let files = fs::read_dir(self.entry.parent()?).ok()?;
        Some(
            files
                .flatten()
                .filter(|file| file.path().extension().is_some_and(|e| e == "json"))
                .filter_map(|file| Entry::read(&file.path()))
                .filter(Entry::runs_session)
                .filter(|entry| entry.resident().is_some())
                .collect(),
        )
    }

    pub fn publish_largest_stoppable(&self, resident: Option<u64>) -> io::Result<()> {
        let entry = Entry::read(&self.entry)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no registry entry"))?;
        let path = entry.vm_dir.join(STOPPABLE);
        let Some(resident) = resident.and_then(|resident| i64::try_from(resident).ok()) else {
            return fs::remove_file(&path).or_else(|error| match error.kind() {
                io::ErrorKind::NotFound => Ok(()),
                _ => Err(error),
            });
        };
        let partial = path.with_extension("partial");
        fs::write(&partial, serde_json::to_vec(&Stoppable { resident })?)?;
        fs::rename(&partial, &path)
    }

    pub fn stops_for_the_host(&self) -> bool {
        let Some(me) = Entry::read(&self.entry) else {
            return false;
        };
        let vms: Vec<(String, i64)> = self
            .running()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|entry| {
                let resident = entry.largest_stoppable()?;
                Some((entry.id, resident))
            })
            .collect();
        ranking(&vms).first() == Some(&me.id.as_str())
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
    fn a_vm_without_a_recorded_qemu_is_never_the_largest() {
        let registry = registry();
        let me = register(&registry, "a", "", None);
        assert!(!Peers::new(me).is_largest());
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn the_vm_with_the_largest_stoppable_process_stops_it_whatever_qemu_holds() {
        let registry = registry();
        let holds_most = register(&registry, "a", "", Some(std::process::id()));
        let grows = register(&registry, "b", "", Some(std::process::id()));
        let silent = register(&registry, "c", "", Some(std::process::id()));
        Peers::new(holds_most.clone())
            .publish_largest_stoppable(Some(500 << 20))
            .unwrap();
        Peers::new(grows.clone())
            .publish_largest_stoppable(Some(2100 << 20))
            .unwrap();
        Peers::new(silent.clone())
            .publish_largest_stoppable(None)
            .unwrap();
        assert!(Peers::new(grows).stops_for_the_host());
        assert!(!Peers::new(holds_most).stops_for_the_host());
        assert!(!Peers::new(silent).stops_for_the_host());
        fs::remove_dir_all(registry).unwrap();
    }
}
