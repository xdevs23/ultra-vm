use super::alias::Home;
use crate::place::Place;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const PROJECT_DIR: &str = "ISOLATED_VM_PROJECT_DIR";
const KEY_DIR: &str = ".cache/isolated-vm-auxiliary";
const KEY_NAME: &str = "id_ed25519";

pub struct Key {
    pub public: PathBuf,
    pub created: bool,
}

struct Keeping {
    directory: PathBuf,
    comment: String,
    in_project: bool,
}

pub fn own_key(place: Place, home: &Home) -> Result<Key, String> {
    let keeping = match place {
        Place::Vm => {
            let project = std::env::var_os(PROJECT_DIR)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .ok_or_else(|| format!("{PROJECT_DIR} is not set; pass --ssh-pubkey"))?;
            Keeping {
                directory: project.join(KEY_DIR),
                comment: format!(
                    "isolated-vm {}",
                    project
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ),
                in_project: true,
            }
        }
        Place::Outside => Keeping {
            directory: home.aliases(),
            comment: format!("isolated-vm-auxiliary {}", super::hostname()?),
            in_project: false,
        },
    };
    key_in(&keeping)
}

fn key_in(keeping: &Keeping) -> Result<Key, String> {
    let private = keeping.directory.join(KEY_NAME);
    let public = private.with_extension("pub");
    let created = !private.is_file();
    if created {
        create(keeping, &private)?;
    } else if !public.is_file() {
        let derived = keygen(&["-y", "-f"], &private)?;
        fs::write(&public, derived).map_err(|error| format!("{}: {error}", public.display()))?;
    }
    Ok(Key { public, created })
}

fn create(keeping: &Keeping, private: &Path) -> Result<(), String> {
    let directory = &keeping.directory;
    let failed = |error: std::io::Error| format!("{}: {error}", directory.display());
    fs::create_dir_all(directory).map_err(failed)?;
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(failed)?;
    if keeping.in_project {
        fs::write(directory.join(".gitignore"), "*\n").map_err(failed)?;
    }
    keygen(
        &[
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            &keeping.comment,
            "-f",
        ],
        private,
    )
    .map(drop)
}

fn keygen(arguments: &[&str], key: &Path) -> Result<Vec<u8>, String> {
    let output = Command::new("ssh-keygen")
        .args(arguments)
        .arg(key)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("ssh-keygen: {error}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "ssh-keygen on {}: {}",
            key.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_made_once_kept_out_of_git_and_its_public_half_restored() {
        let project = std::env::temp_dir().join(format!("auxiliary-key-{}", std::process::id()));
        let _ = fs::remove_dir_all(&project);
        fs::create_dir_all(&project).unwrap();
        let keeping = Keeping {
            directory: project.join(KEY_DIR),
            comment: "isolated-vm test".into(),
            in_project: true,
        };

        let first = key_in(&keeping).unwrap();
        assert!(first.created);
        let directory = &keeping.directory;
        assert_eq!(
            fs::read_to_string(directory.join(".gitignore")).unwrap(),
            "*\n"
        );
        let text = fs::read_to_string(&first.public).unwrap();
        assert!(text.starts_with("ssh-ed25519 "));

        fs::remove_file(&first.public).unwrap();
        let again = key_in(&keeping).unwrap();
        assert!(!again.created);
        let restored = fs::read_to_string(&again.public).unwrap();
        assert_eq!(
            restored.split_whitespace().take(2).collect::<Vec<_>>(),
            text.split_whitespace().take(2).collect::<Vec<_>>()
        );
        let _ = fs::remove_dir_all(project);
    }
}
