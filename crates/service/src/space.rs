use serde::{Deserialize, Serialize};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Volume {
    pub path: PathBuf,
    pub size: u64,
    pub available: u64,
}

impl Volume {
    pub fn read(path: PathBuf) -> Option<Self> {
        let stat = nix::sys::statvfs::statvfs(&path).ok()?;
        let fragment = stat.fragment_size();
        Some(Volume {
            size: stat.blocks().checked_mul(fragment)?,
            available: stat.blocks_available().checked_mul(fragment)?,
            path,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Space {
    Vm,
    Image,
    Project,
    ImageAndProject,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostDisks {
    pub image: Option<Volume>,
    pub project: Option<Volume>,
    pub shared: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceVolume {
    pub space: Space,
    pub volume: Volume,
}

fn device(path: &Path) -> Option<u64> {
    path.metadata().ok().map(|metadata| metadata.dev())
}

impl HostDisks {
    pub fn read(image: &Path, project: Option<&Path>) -> Self {
        let shared = device(image).is_some_and(|image| project.and_then(device) == Some(image));
        HostDisks {
            image: Volume::read(image.to_path_buf()),
            project: project.and_then(|project| Volume::read(project.to_path_buf())),
            shared,
        }
    }

    pub fn spaces(&self) -> Vec<(Space, &Volume)> {
        match (&self.image, &self.project, self.shared) {
            (Some(_), Some(project), true) => vec![(Space::ImageAndProject, project)],
            (image, project, _) => [(Space::Image, image), (Space::Project, project)]
                .into_iter()
                .filter_map(|(space, volume)| Some((space, volume.as_ref()?)))
                .collect(),
        }
    }

    pub fn volumes(&self) -> Vec<SpaceVolume> {
        self.spaces()
            .into_iter()
            .map(|(space, volume)| SpaceVolume {
                space,
                volume: volume.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(path: &str) -> Option<Volume> {
        Some(Volume {
            path: path.into(),
            size: 100,
            available: 10,
        })
    }

    fn spaces(disks: &HostDisks) -> Vec<Space> {
        disks.spaces().into_iter().map(|(space, _)| space).collect()
    }

    #[test]
    fn a_disk_with_both_the_image_and_the_project_is_one_space_named_by_the_project() {
        let disks = HostDisks {
            image: volume("/vms/1"),
            project: volume("/work/project"),
            shared: true,
        };
        assert_eq!(spaces(&disks), [Space::ImageAndProject]);
        assert_eq!(disks.spaces()[0].1.path, Path::new("/work/project"));
    }

    #[test]
    fn separate_disks_are_separate_spaces() {
        let disks = HostDisks {
            image: volume("/vms/1"),
            project: volume("/work/project"),
            shared: false,
        };
        assert_eq!(spaces(&disks), [Space::Image, Space::Project]);
    }

    #[test]
    fn a_disk_that_was_not_read_is_left_out() {
        let disks = HostDisks {
            image: volume("/vms/1"),
            project: None,
            shared: false,
        };
        assert_eq!(spaces(&disks), [Space::Image]);
    }
}
