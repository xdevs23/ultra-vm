use crate::name::Name;
use crate::proto::Mode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Export {
    pub path: String,
    pub mode: Mode,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Shares {
    namespace: String,
    exports: Vec<Export>,
}

pub struct ExportRecord {
    file: PathBuf,
    shares: BTreeMap<Name, Shares>,
}

impl ExportRecord {
    pub fn open(file: &Path) -> Result<Self, String> {
        let shares = match fs::read(file) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| format!("{}: {error}", file.display()))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(format!("{}: {error}", file.display())),
        };
        Ok(Self {
            file: file.to_owned(),
            shares,
        })
    }

    pub fn namespace(
        &mut self,
        name: &Name,
        draw: impl FnOnce() -> Result<String, String>,
    ) -> Result<String, String> {
        if let Some(shares) = self.shares.get(name) {
            return Ok(shares.namespace.clone());
        }
        let namespace = draw()?;
        let shares = Shares {
            namespace: namespace.clone(),
            exports: Vec::new(),
        };
        self.shares.insert(name.clone(), shares);
        self.save()?;
        Ok(namespace)
    }

    pub fn exports(&self) -> impl Iterator<Item = (&Name, &Export)> {
        self.shares
            .iter()
            .flat_map(|(name, shares)| shares.exports.iter().map(move |export| (name, export)))
    }

    pub fn remember(&mut self, name: &Name, export: Export) -> Result<(), String> {
        let shares = self
            .shares
            .get_mut(name)
            .ok_or_else(|| format!("{name} has no recorded namespace"))?;
        shares.exports.retain(|kept| kept.path != export.path);
        shares.exports.push(export);
        self.save()
    }

    pub fn forget(&mut self, name: &Name, path: &str) -> Result<(), String> {
        if let Some(shares) = self.shares.get_mut(name) {
            shares.exports.retain(|kept| kept.path != path);
        }
        self.save()
    }

    fn save(&self) -> Result<(), String> {
        let failed = |error: io::Error| format!("{}: {error}", self.file.display());
        let text = serde_json::to_vec_pretty(&self.shares).map_err(|error| error.to_string())?;
        let temporary = self.file.with_extension("partial");
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)
            .and_then(|mut file| file.write_all(&text).and_then(|()| file.sync_all()))
            .map_err(failed)?;
        fs::rename(&temporary, &self.file).map_err(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch(label: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("auxiliary-record-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn export(path: &str, mode: Mode) -> Export {
        Export {
            path: path.into(),
            mode,
        }
    }

    #[test]
    fn the_namespace_and_the_exports_outlive_the_process() {
        let directory = scratch("outlive");
        let file = directory.join("exports.json");
        let builder: Name = "builder".parse().unwrap();

        let mut record = ExportRecord::open(&file).unwrap();
        let namespace = record
            .namespace(&builder, || Ok("builder-1".into()))
            .unwrap();
        record
            .remember(&builder, export("/srv/out", Mode::Rw))
            .unwrap();
        record
            .remember(&builder, export("/srv/cache", Mode::Rw))
            .unwrap();
        record
            .remember(&builder, export("/srv/out", Mode::Ro))
            .unwrap();
        record.forget(&builder, "/srv/cache").unwrap();

        let mut again = ExportRecord::open(&file).unwrap();
        let drawn_again = again.namespace(&builder, || Ok("builder-2".into()));
        assert_eq!(drawn_again.unwrap(), namespace);
        assert_eq!(
            again.exports().collect::<Vec<_>>(),
            [(&builder, &export("/srv/out", Mode::Ro))]
        );
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn each_alias_keeps_a_namespace_and_exports_of_its_own() {
        let directory = scratch("aliases");
        let file = directory.join("exports.json");
        let builder: Name = "builder".parse().unwrap();
        let build_server: Name = "build-server".parse().unwrap();

        let mut record = ExportRecord::open(&file).unwrap();
        let first = record.namespace(&builder, || Ok("builder-1".into()));
        let second = record.namespace(&build_server, || Ok("build-server-1".into()));
        assert_ne!(first.unwrap(), second.unwrap());
        record
            .remember(&builder, export("/srv/out", Mode::Ro))
            .unwrap();
        record
            .remember(&build_server, export("/srv/out", Mode::Rw))
            .unwrap();

        let again = ExportRecord::open(&file).unwrap();
        assert_eq!(
            again.exports().collect::<Vec<_>>(),
            [
                (&build_server, &export("/srv/out", Mode::Rw)),
                (&builder, &export("/srv/out", Mode::Ro)),
            ]
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn an_export_without_a_namespace_is_not_recorded() {
        let directory = scratch("unnamed");
        let mut record = ExportRecord::open(&directory.join("exports.json")).unwrap();
        let builder: Name = "builder".parse().unwrap();
        assert!(record
            .remember(&builder, export("/srv/out", Mode::Ro))
            .is_err());
        assert_eq!(record.exports().count(), 0);
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn a_damaged_record_is_reported_and_left_alone() {
        let directory = scratch("damaged");
        let file = directory.join("exports.json");
        fs::write(&file, "{ not json").unwrap();
        assert!(ExportRecord::open(&file)
            .err()
            .unwrap()
            .contains("exports.json"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "{ not json");
        let _ = fs::remove_dir_all(directory);
    }
}
