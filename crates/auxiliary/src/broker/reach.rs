use super::table;
use super::voidport::{Control, Resolution, Rule, ShareMode};
use nix::unistd::{access, AccessFlags};
use std::path::PathBuf;

pub struct Reached {
    pub host_path: String,
    pub allowed: ShareMode,
    pub namespace_path: String,
    pub rules: Vec<Rule>,
}

pub enum NotServed {
    Refused(String),
    Failed(String),
}

impl NotServed {
    pub fn into_reason(self) -> String {
        match self {
            Self::Refused(reason) | Self::Failed(reason) => reason,
        }
    }
}

pub trait Reach {
    fn reach(&self, path: &str) -> Result<Reached, NotServed>;
}

pub struct VmNamespace {
    pub namespace: String,
    pub server: Control,
    pub mount_table: PathBuf,
}

impl Reach for VmNamespace {
    fn reach(&self, path: &str) -> Result<Reached, NotServed> {
        let table = std::fs::read_to_string(&self.mount_table).map_err(|error| {
            NotServed::Failed(format!("{}: {error}", self.mount_table.display()))
        })?;
        let namespace_path = table::namespace_path(&table, path);
        let resolution = self
            .server
            .resolve(&self.namespace, &namespace_path)
            .map_err(NotServed::Failed)?;
        let (allowed, host_path) = match resolution {
            Resolution::Host { mode, host_path } => (mode, host_path),
            Resolution::Synthesized {} => {
                return Err(NotServed::Refused(format!(
                    "{path} only leads to shared paths in this VM and is not shared itself"
                )))
            }
            Resolution::Absent {} => {
                return Err(NotServed::Refused(format!(
                    "{path} is not shared with this VM"
                )))
            }
        };
        let rules = self
            .server
            .rules(&self.namespace)
            .map_err(NotServed::Failed)?;
        Ok(Reached {
            host_path,
            allowed,
            namespace_path,
            rules,
        })
    }
}

pub struct UserFiles;

impl Reach for UserFiles {
    fn reach(&self, path: &str) -> Result<Reached, NotServed> {
        let host_path = std::fs::canonicalize(path)
            .map_err(|error| NotServed::Refused(format!("{path}: {error}")))?
            .into_os_string()
            .into_string()
            .map_err(|_| NotServed::Refused(format!("{path} is not valid UTF-8")))?;
        let allowed = if access(host_path.as_str(), AccessFlags::W_OK).is_ok() {
            ShareMode::Rw
        } else {
            ShareMode::Ro
        };
        Ok(Reached {
            namespace_path: host_path.clone(),
            host_path,
            allowed,
            rules: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_user_may_share_what_it_reads_and_write_only_what_it_writes() {
        let root = std::env::temp_dir().join(format!("auxiliary-reach-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (writable, readable) = (root.join("writable"), root.join("readable"));
        fs::create_dir_all(&writable).unwrap();
        fs::create_dir_all(&readable).unwrap();
        fs::set_permissions(&readable, fs::Permissions::from_mode(0o500)).unwrap();
        let reach = |path: &std::path::Path| UserFiles.reach(path.to_str().unwrap());

        let reached = reach(&writable.join("../writable")).ok().unwrap();
        assert_eq!(reached.host_path, writable.to_str().unwrap());
        assert_eq!(reached.namespace_path, reached.host_path);
        assert!(reached.rules.is_empty());
        let allowed = reach(&readable).ok().map(|reached| reached.allowed);
        let missing = reach(&root.join("missing"));

        fs::set_permissions(&readable, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(reached.allowed, ShareMode::Rw);
        if !nix::unistd::geteuid().is_root() {
            assert_eq!(allowed, Some(ShareMode::Ro));
        }
        assert!(matches!(missing, Err(NotServed::Refused(_))));
    }
}
