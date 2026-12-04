use crate::service_manager::Manager;
use std::path::{Path, PathBuf};
use std::time::Duration;

const FILESYSTEMS: &str = "/proc/filesystems";
const KERNEL_MOUNT_STARTS_WITHIN: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountClient {
    Kernel,
    Fuse,
}

pub struct Tools {
    pub voidport: PathBuf,
    pub sh: PathBuf,
    pub mount: PathBuf,
    pub umount: PathBuf,
}

pub struct FileBind<'a> {
    pub staging: &'a Path,
    pub file: &'a str,
    pub path: &'a str,
}

impl MountClient {
    pub fn of_this_process(manager: Manager) -> Result<Self, String> {
        let filesystems = std::fs::read_to_string(FILESYSTEMS)
            .map_err(|error| format!("{FILESYSTEMS}: {error}"))?;
        Ok(Self::for_manager(manager, &filesystems))
    }

    fn for_manager(manager: Manager, filesystems: &str) -> Self {
        if manager == Manager::System && registers_voidport(filesystems) {
            Self::Kernel
        } else {
            Self::Fuse
        }
    }

    pub fn unit_properties(
        self,
        tools: &Tools,
        client_mountpoint: &Path,
        bind: Option<&FileBind>,
    ) -> Vec<String> {
        let mut properties = match self {
            Self::Kernel => vec![
                "Type=oneshot".to_owned(),
                "RemainAfterExit=yes".to_owned(),
                format!("TimeoutStartSec={}", KERNEL_MOUNT_STARTS_WITHIN.as_secs()),
            ],
            Self::Fuse => vec!["Restart=always".to_owned(), "RestartSec=2".to_owned()],
        };
        properties.push(format!(
            "ExecStartPre=-{} -c 'findmnt -rn --mountpoint \"$$1\" >/dev/null \
             && exec \"$$0\" umount \"$$1\"' {} {}",
            tools.sh.display(),
            tools.voidport.display(),
            client_mountpoint.display()
        ));
        if let Some(FileBind {
            staging,
            file,
            path,
        }) = bind
        {
            match self {
                Self::Kernel => {
                    properties.push(format!(
                        "ExecStartPost={} --bind {}/{file} {path}",
                        tools.mount.display(),
                        staging.display()
                    ));
                    properties.push(format!(
                        "ExecStopPost=-{} -l {path}",
                        tools.umount.display()
                    ));
                }
                Self::Fuse => {
                    properties.push(format!(
                        "ExecStartPost={} -c 'for _ in $$(seq 60); do \
                         findmnt -rn --mountpoint \"$$1\" >/dev/null && break; sleep 0.5; done; \
                         exec mount --bind \"$$1/$$2\" \"$$3\"' bind {} {file} {path}",
                        tools.sh.display(),
                        staging.display(),
                    ));
                    properties.push(format!("ExecStopPost=-{} {path}", tools.umount.display()));
                }
            }
        }
        if self == Self::Kernel {
            properties.push(format!(
                "ExecStopPost=-{} -l {}",
                tools.umount.display(),
                client_mountpoint.display()
            ));
        }
        properties
    }
}

fn registers_voidport(filesystems: &str) -> bool {
    filesystems
        .lines()
        .any(|line| line.rsplit('\t').next() == Some("voidport"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WITH_VOIDPORT: &str = "nodev\tsysfs\nnodev\tproc\n\text4\nnodev\tvoidport\nnodev\tfuse\n";
    const WITHOUT_VOIDPORT: &str = "nodev\tsysfs\n\text4\nnodev\tfuse\nnodev\tvoidportfs\n";

    fn tools() -> Tools {
        Tools {
            voidport: "/bin/voidport".into(),
            sh: "/bin/sh".into(),
            mount: "/bin/mount".into(),
            umount: "/bin/umount".into(),
        }
    }

    #[test]
    fn only_a_line_naming_voidport_as_its_filesystem_registers_it() {
        assert!(registers_voidport(WITH_VOIDPORT));
        assert!(registers_voidport("\tvoidport"));
        assert!(!registers_voidport(WITHOUT_VOIDPORT));
        assert!(!registers_voidport("voidport\tsysfs\n"));
        assert!(!registers_voidport(""));
    }

    #[test]
    fn the_kernel_mounts_only_for_root_with_the_module_registered() {
        assert_eq!(
            MountClient::for_manager(Manager::System, WITH_VOIDPORT),
            MountClient::Kernel
        );
        assert_eq!(
            MountClient::for_manager(Manager::User, WITH_VOIDPORT),
            MountClient::Fuse
        );
        assert_eq!(
            MountClient::for_manager(Manager::System, WITHOUT_VOIDPORT),
            MountClient::Fuse
        );
    }

    fn stop_commands(properties: &[String]) -> Vec<&str> {
        properties
            .iter()
            .filter(|property| property.starts_with("ExecStop"))
            .map(String::as_str)
            .collect()
    }

    #[test]
    fn a_kernel_mount_is_a_oneshot_that_unmounts_on_stop() {
        let properties = MountClient::Kernel.unit_properties(&tools(), Path::new("/src"), None);
        assert!(properties.contains(&"Type=oneshot".to_owned()));
        assert!(properties.contains(&"RemainAfterExit=yes".to_owned()));
        assert!(properties.contains(&"TimeoutStartSec=30".to_owned()));
        assert!(!properties
            .iter()
            .any(|property| property.starts_with("Restart")));
        assert!(!properties
            .iter()
            .any(|property| property.starts_with("ExecStartPost=")));
        assert_eq!(
            stop_commands(&properties),
            ["ExecStopPost=-/bin/umount -l /src"]
        );
    }

    #[test]
    fn a_kernel_file_mount_binds_at_once_and_unbinds_before_unmounting() {
        let staging = Path::new("/run/staging/etc/settings");
        let bind = FileBind {
            staging,
            file: "settings",
            path: "/etc/settings",
        };
        let properties = MountClient::Kernel.unit_properties(&tools(), staging, Some(&bind));
        assert!(properties.contains(&"TimeoutStartSec=30".to_owned()));
        assert!(properties.contains(
            &"ExecStartPost=/bin/mount --bind /run/staging/etc/settings/settings /etc/settings"
                .to_owned()
        ));
        assert_eq!(
            stop_commands(&properties),
            [
                "ExecStopPost=-/bin/umount -l /etc/settings",
                "ExecStopPost=-/bin/umount -l /run/staging/etc/settings",
            ]
        );
    }

    #[test]
    fn a_fuse_mount_stays_in_the_foreground_and_restarts() {
        let staging = Path::new("/run/staging/etc/settings");
        let bind = FileBind {
            staging,
            file: "settings",
            path: "/etc/settings",
        };
        for bind in [None, Some(&bind)] {
            let properties = MountClient::Fuse.unit_properties(&tools(), staging, bind);
            assert!(properties.contains(&"Restart=always".to_owned()));
            assert!(properties.contains(&"RestartSec=2".to_owned()));
            assert!(!properties
                .iter()
                .any(|property| property.starts_with("Type=")
                    || property.starts_with("RemainAfterExit=")
                    || property.starts_with("TimeoutStartSec=")
                    || property.starts_with("ExecStop=")));
        }
    }
}
