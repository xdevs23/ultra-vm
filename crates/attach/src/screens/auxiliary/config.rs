use serde_json::{json, Map, Value};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use vm_auxiliary::manager::ssh::same_key;
use vm_auxiliary::proto::Mode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    pub path: String,
    pub mode: Mode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remembered {
    pub key: String,
    pub from: String,
    pub approved: String,
}

pub struct Config {
    path: PathBuf,
    document: Map<String, Value>,
}

impl Config {
    fn location() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
        Some(base.join(env!("ISOLATED_VM_CONFIG_NAME")).join("auxiliary-config"))
    }

    pub fn open() -> Result<Self, String> {
        let path =
            Self::location().ok_or_else(|| "neither XDG_CONFIG_HOME nor HOME is set".to_owned())?;
        Self::load(path).map_err(|error| error.to_string())
    }

    pub fn load(path: PathBuf) -> io::Result<Self> {
        let document = Self::read(&path)?;
        Ok(Self { path, document })
    }

    pub fn reload(&mut self) -> io::Result<()> {
        self.document = Self::read(&self.path)?;
        Ok(())
    }

    fn read(path: &Path) -> io::Result<Map<String, Value>> {
        let document = match fs::read(path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(Value::Object(document)) => document,
                _ => {
                    return Err(io::Error::other(format!(
                        "{} is not a JSON object; fix it by hand first",
                        path.display()
                    )))
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Map::new(),
            Err(error) => return Err(error),
        };
        Ok(document)
    }

    fn array(&self, path: &[&str]) -> Option<&Vec<Value>> {
        let (last, objects) = path.split_last()?;
        objects
            .iter()
            .try_fold(&self.document, |object, key| object.get(*key)?.as_object())?
            .get(*last)?
            .as_array()
    }

    fn array_mut(&mut self, path: &[&str]) -> &mut Vec<Value> {
        let (last, objects) = path.split_last().expect("a path of at least one key");
        let object = objects.iter().fold(&mut self.document, |object, key| {
            let value = object.entry(*key).or_insert_with(|| json!({}));
            if !value.is_object() {
                *value = json!({});
            }
            value.as_object_mut().expect("made an object above")
        });
        let array = object.entry(*last).or_insert_with(|| json!([]));
        if !array.is_array() {
            *array = json!([]);
        }
        array.as_array_mut().expect("made an array above")
    }

    fn mounts(&self) -> Option<&Vec<Value>> {
        self.array(&["voidport", "mounts"])
    }

    fn mounts_mut(&mut self) -> &mut Vec<Value> {
        self.array_mut(&["voidport", "mounts"])
    }

    pub fn folders(&self) -> Vec<Folder> {
        self.mounts()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let path = entry.get("source")?.as_str()?.to_owned();
                let mode = match entry.get("mode")?.as_str()? {
                    "rw" => Mode::Rw,
                    "ro" => Mode::Ro,
                    _ => return None,
                };
                Some(Folder { path, mode })
            })
            .collect()
    }

    fn position(&self, path: &str) -> Option<usize> {
        self.mounts()?
            .iter()
            .position(|entry| entry.get("source").and_then(Value::as_str) == Some(path))
    }

    pub fn add(&mut self, folder: &Folder) {
        self.mounts_mut()
            .push(json!({ "source": folder.path, "mode": folder.mode.to_string() }));
    }

    pub fn set_mode(&mut self, path: &str, mode: Mode) {
        if let Some(index) = self.position(path) {
            self.mounts_mut()[index]["mode"] = json!(mode.to_string());
        }
    }

    pub fn remove(&mut self, path: &str) {
        if let Some(index) = self.position(path) {
            self.mounts_mut().remove(index);
        }
    }

    pub fn remembered(&self, auxiliary: &str) -> Vec<Remembered> {
        self.array(&["auxiliaries", auxiliary, "authorizedKeys"])
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let text = |field: &str| Some(entry.get(field)?.as_str()?.to_owned());
                Some(Remembered {
                    key: text("key")?,
                    from: text("from").unwrap_or_default(),
                    approved: text("approved").unwrap_or_default(),
                })
            })
            .collect()
    }

    pub fn remember(&mut self, auxiliary: &str, remembered: &Remembered) {
        self.forget(auxiliary, &remembered.key);
        self.array_mut(&["auxiliaries", auxiliary, "authorizedKeys"])
            .push(json!({
                "key": remembered.key,
                "from": remembered.from,
                "approved": remembered.approved,
            }));
    }

    pub fn forget(&mut self, auxiliary: &str, key: &str) {
        let path = ["auxiliaries", auxiliary, "authorizedKeys"];
        if self.array(&path).is_some() {
            self.array_mut(&path).retain(|entry| {
                !entry
                    .get("key")
                    .and_then(Value::as_str)
                    .is_some_and(|known| same_key(known, key))
            });
        }
    }

    pub fn change<T>(
        &mut self,
        apply: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let failed =
            |config: &Self, error: io::Error| format!("{}: {error}", config.path.display());
        self.reload().map_err(|error| failed(self, error))?;
        let done = apply(self)?;
        self.save().map_err(|error| failed(self, error))?;
        Ok(done)
    }

    pub fn save(&self) -> io::Result<()> {
        let directory = self.path.parent().expect("a file in a directory");
        fs::create_dir_all(directory)?;
        let temporary = directory.join(".auxiliary-config.partial");
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        serde_json::to_writer_pretty(&mut file, &self.document).map_err(io::Error::other)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        fs::rename(&temporary, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("attach-aux-config-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        path.join("config/auxiliary-config")
    }

    #[test]
    fn changes_keep_everything_else_in_the_file() {
        let path = scratch("keep");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"note": 1, "voidport": {"other": true, "mounts": [
                {"source": "/a", "mode": "ro", "extra": "x"}, {"source": 3}]}}"#,
        )
        .unwrap();
        let mut config = Config::load(path.clone()).unwrap();
        assert_eq!(
            config.folders(),
            vec![Folder {
                path: "/a".into(),
                mode: Mode::Ro
            }]
        );
        config.set_mode("/a", Mode::Rw);
        config.add(&Folder {
            path: "/b".into(),
            mode: Mode::Ro,
        });
        config.save().unwrap();

        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["note"], 1);
        assert_eq!(saved["voidport"]["other"], true);
        assert_eq!(saved["voidport"]["mounts"][0]["extra"], "x");
        assert_eq!(saved["voidport"]["mounts"][1]["source"], 3);

        let mut config = Config::load(path.clone()).unwrap();
        assert_eq!(
            config.folders(),
            vec![
                Folder {
                    path: "/a".into(),
                    mode: Mode::Rw
                },
                Folder {
                    path: "/b".into(),
                    mode: Mode::Ro
                },
            ]
        );
        config.remove("/a");
        assert_eq!(config.folders().len(), 1);
    }

    #[test]
    fn keys_are_remembered_per_auxiliary_once_and_forgotten_by_their_data() {
        let path = scratch("keys");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"auxiliaries": {"build-server": {"port": 47213}}}"#,
        )
        .unwrap();
        let mut config = Config::load(path.clone()).unwrap();
        let remembered = |key: &str| Remembered {
            key: key.into(),
            from: "3f9a1c07d2e4-workstation".into(),
            approved: "2026-10-25".into(),
        };
        config.remember("build-server", &remembered("ssh-ed25519 AAAA first"));
        config.remember("build-server", &remembered("ssh-ed25519 AAAA again"));
        config.remember("other", &remembered("ssh-ed25519 BBBB"));
        config.save().unwrap();

        let mut config = Config::load(path.clone()).unwrap();
        assert_eq!(
            config.remembered("build-server"),
            vec![remembered("ssh-ed25519 AAAA again")]
        );
        config.forget("build-server", "ssh-ed25519 AAAA");
        config.forget("absent", "ssh-ed25519 AAAA");
        assert!(config.remembered("build-server").is_empty());
        assert_eq!(config.remembered("other").len(), 1);
        config.save().unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["auxiliaries"]["build-server"]["port"], 47213);
        assert!(saved["auxiliaries"].get("absent").is_none());
    }

    #[test]
    fn a_change_starts_from_the_file_on_disk() {
        let path = scratch("reload");
        let mut folders = Config::load(path.clone()).unwrap();
        let mut keys = Config::load(path.clone()).unwrap();
        keys.remember(
            "build-server",
            &Remembered {
                key: "ssh-ed25519 AAAA".into(),
                from: String::new(),
                approved: String::new(),
            },
        );
        keys.save().unwrap();
        folders.reload().unwrap();
        folders.add(&Folder {
            path: "/srv".into(),
            mode: Mode::Ro,
        });
        folders.save().unwrap();
        let config = Config::load(path).unwrap();
        assert_eq!(config.remembered("build-server").len(), 1);
        assert_eq!(config.folders().len(), 1);
    }

    #[test]
    fn an_absent_file_is_empty_and_a_broken_one_is_never_overwritten() {
        let path = scratch("broken");
        let mut config = Config::load(path.clone()).unwrap();
        assert!(config.folders().is_empty());
        config.add(&Folder {
            path: "/srv".into(),
            mode: Mode::Rw,
        });
        config.save().unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::write(&path, "not json").unwrap();
        assert!(Config::load(path).is_err());
    }
}
