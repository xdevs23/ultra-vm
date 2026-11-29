use crate::name::Name;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub struct Home {
    pub home: PathBuf,
    pub state: PathBuf,
}

impl Home {
    pub fn from_env() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/root"));
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state"))
            .join("isolated-vm-auxiliary");
        Self { home, state }
    }

    pub fn aliases(&self) -> PathBuf {
        self.home.join(".ssh/isolated-vm-auxiliary")
    }

    pub fn target(&self, name: &Name) -> Result<SocketAddr, String> {
        fs::read_to_string(self.state.join(name.as_str()))
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .ok_or_else(|| {
                format!("not connected to {name}: run `isolated-vm-auxiliary connect` first")
            })
    }

    pub fn connected(&self) -> io::Result<Vec<Name>> {
        let entries = match fs::read_dir(&self.state) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut names = Vec::new();
        for entry in entries {
            if let Some(name) = entry?.file_name().to_str().and_then(|n| n.parse().ok()) {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    pub fn forget(&self, name: &Name) -> io::Result<()> {
        let aliases = self.aliases();
        for file in [
            self.state.join(name.as_str()),
            aliases.join(format!("{name}.conf")),
            aliases.join(format!("{name}.known_hosts")),
        ] {
            match fs::remove_file(&file) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }

    pub fn remember(
        &self,
        name: &Name,
        target: SocketAddr,
        host_key: &str,
        identity: Option<&Path>,
        program: &Path,
    ) -> io::Result<()> {
        private_dir(&self.state)?;
        fs::write(self.state.join(name.as_str()), format!("{target}\n"))?;

        let aliases = self.aliases();
        private_dir(&self.home.join(".ssh"))?;
        private_dir(&aliases)?;
        let known_hosts = aliases.join(format!("{name}.known_hosts"));
        fs::write(&known_hosts, format!("{name} {host_key}\n"))?;
        let mut alias = format!(
            "Host {name}\n  User root\n  HostKeyAlias {name}\n  \
             ProxyCommand {} proxy --name {name}\n  UserKnownHostsFile \"{}\"\n  \
             StrictHostKeyChecking yes\n",
            program.display(),
            known_hosts.display()
        );
        if let Some(identity) = identity {
            alias.push_str(&format!("  IdentityFile \"{}\"\n", identity.display()));
        }
        fs::write(aliases.join(format!("{name}.conf")), alias)?;
        self.include(&aliases)
    }

    fn include(&self, aliases: &Path) -> io::Result<()> {
        let config = self.home.join(".ssh/config");
        let line = format!("Include {}/*.conf", aliases.display());
        let present = match fs::read_to_string(&config) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        if present.lines().any(|existing| existing.trim() == line) {
            return Ok(());
        }
        fs::write(&config, format!("{line}\n{present}"))?;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600))
    }
}

fn private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_alias_leads_through_proxy_and_the_include_comes_first() {
        let root = std::env::temp_dir().join(format!("auxiliary-alias-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = Home {
            home: root.join("home"),
            state: root.join("state"),
        };
        fs::create_dir_all(home.home.join(".ssh")).unwrap();
        fs::write(home.home.join(".ssh/config"), "Host other\n  User git\n").unwrap();
        let name: Name = "build-server".parse().unwrap();
        let target: SocketAddr = "192.0.2.40:47213".parse().unwrap();
        for _ in 0..2 {
            home.remember(
                &name,
                target,
                "ssh-ed25519 AAAA",
                Some(Path::new("/root/.ssh/id_ed25519")),
                Path::new("/bin/isolated-vm-auxiliary"),
            )
            .unwrap();
        }
        assert_eq!(home.target(&name).unwrap(), target);
        let config = fs::read_to_string(home.home.join(".ssh/config")).unwrap();
        assert!(config.starts_with("Include "));
        assert_eq!(config.matches("Include ").count(), 1);
        assert!(config.ends_with("Host other\n  User git\n"));
        let alias = fs::read_to_string(
            home.home
                .join(".ssh/isolated-vm-auxiliary/build-server.conf"),
        )
        .unwrap();
        assert!(alias.contains("ProxyCommand /bin/isolated-vm-auxiliary proxy --name build-server"));
        assert!(alias.contains("IdentityFile \"/root/.ssh/id_ed25519\""));

        assert_eq!(home.connected().unwrap(), vec![name.clone()]);
        home.forget(&name).unwrap();
        assert!(home.connected().unwrap().is_empty());
        assert!(home.target(&name).is_err());
        assert!(!home
            .home
            .join(".ssh/isolated-vm-auxiliary/build-server.conf")
            .exists());
        home.forget(&name).unwrap();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn an_unknown_auxiliary_says_how_to_connect() {
        let home = Home {
            home: PathBuf::from("/nonexistent"),
            state: PathBuf::from("/nonexistent"),
        };
        let error = home.target(&"x".parse().unwrap()).unwrap_err();
        assert!(error.contains("isolated-vm-auxiliary connect"));
    }
}
