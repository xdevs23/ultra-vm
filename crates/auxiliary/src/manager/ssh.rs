use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Sshd {
    pub authorized_keys: PathBuf,
    pub host_key: PathBuf,
}

impl Sshd {
    pub fn guest() -> Self {
        Self {
            authorized_keys: "/root/.ssh/authorized_keys".into(),
            host_key: "/etc/ssh/ssh_host_ed25519_key.pub".into(),
        }
    }
}

pub fn fingerprint(key: &str) -> Option<String> {
    let mut keygen = Command::new("ssh-keygen")
        .args(["-l", "-f", "/dev/stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    keygen.stdin.take()?.write_all(key.as_bytes()).ok()?;
    let output = keygen.wait_with_output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub fn same_key(a: &str, b: &str) -> bool {
    fn material(key: &str) -> (Option<&str>, Option<&str>) {
        let mut fields = key.split_whitespace();
        (fields.next(), fields.next())
    }
    matches!(material(a), (Some(_), Some(_))) && material(a) == material(b)
}

pub fn is_authorized(keys: &Path, key: &str) -> bool {
    fs::read_to_string(keys)
        .unwrap_or_default()
        .lines()
        .any(|line| same_key(line, key))
}

pub fn authorize(keys: &Path, key: &str) -> io::Result<()> {
    if let Some(directory) = keys.parent() {
        fs::create_dir_all(directory)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    let present = fs::read_to_string(keys).unwrap_or_default();
    if present.lines().any(|line| same_key(line, key)) {
        return Ok(());
    }
    let mut file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(keys)?;
    if !present.is_empty() && !present.ends_with('\n') {
        file.write_all(b"\n")?;
    }
    writeln!(file, "{key}")
}

pub fn deauthorize(keys: &Path, key: &str) -> io::Result<()> {
    let present = match fs::read_to_string(keys) {
        Ok(present) => present,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !present.lines().any(|line| same_key(line, key)) {
        return Ok(());
    }
    let kept: String = present
        .lines()
        .filter(|line| !same_key(line, key))
        .map(|line| format!("{line}\n"))
        .collect();
    let temporary = keys.with_extension("partial");
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?
        .write_all(kept.as_bytes())?;
    fs::rename(&temporary, keys)
}

pub fn host_key(path: &Path) -> io::Result<String> {
    let text = fs::read_to_string(path)?;
    let fields: Vec<&str> = text.split_whitespace().take(2).collect();
    match fields.as_slice() {
        [kind, key] => Ok(format!("{kind} {key}")),
        _ => Err(io::Error::other(format!(
            "{} is not a public key",
            path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("auxiliary-ssh-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn a_key_is_authorized_once() {
        let dir = scratch("authorize");
        let keys = dir.join(".ssh/authorized_keys");
        fs::create_dir_all(keys.parent().unwrap()).unwrap();
        fs::write(&keys, "ssh-ed25519 AAAA launcher").unwrap();
        authorize(&keys, "ssh-ed25519 BBBB agent").unwrap();
        authorize(&keys, "ssh-ed25519 BBBB renamed").unwrap();
        assert_eq!(
            fs::read_to_string(&keys).unwrap(),
            "ssh-ed25519 AAAA launcher\nssh-ed25519 BBBB agent\n"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_forgotten_key_is_no_longer_authorized_and_the_others_stay() {
        let dir = scratch("deauthorize");
        fs::create_dir_all(&dir).unwrap();
        let keys = dir.join("authorized_keys");
        fs::write(&keys, "ssh-ed25519 AAAA launcher\nssh-ed25519 BBBB agent\n").unwrap();
        assert!(is_authorized(&keys, "ssh-ed25519 BBBB renamed"));
        deauthorize(&keys, "ssh-ed25519 BBBB").unwrap();
        assert!(!is_authorized(&keys, "ssh-ed25519 BBBB agent"));
        assert!(is_authorized(&keys, "ssh-ed25519 AAAA"));
        assert_eq!(
            fs::metadata(&keys).unwrap().permissions().mode() & 0o777,
            0o600
        );
        deauthorize(&dir.join("absent"), "ssh-ed25519 BBBB").unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn keys_compare_by_type_and_data() {
        assert!(same_key("ssh-ed25519 AAAA one", "ssh-ed25519 AAAA two"));
        assert!(!same_key("ssh-ed25519 AAAA", "ssh-rsa AAAA"));
        assert!(!same_key("ssh-ed25519", "ssh-ed25519"));
    }

    #[test]
    fn the_host_key_drops_its_comment() {
        let dir = scratch("host-key");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key.pub");
        fs::write(&path, "ssh-ed25519 AAAAC3 root@builder\n").unwrap();
        assert_eq!(host_key(&path).unwrap(), "ssh-ed25519 AAAAC3");
        fs::write(&path, "garbage\n").unwrap();
        assert!(host_key(&path).is_err());
        let _ = fs::remove_dir_all(dir);
    }
}
