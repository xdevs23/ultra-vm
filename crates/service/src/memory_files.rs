use crate::proto::DeletedFile;
use procfs::process::Process;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const STAT_BLOCK: u64 = 512;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryMount {
    pub path: PathBuf,
    pub used: u64,
}

#[derive(Debug, Clone, Copy)]
enum Filesystem {
    Tmpfs,
    Ramfs,
}

impl Filesystem {
    fn of(fs_type: &str) -> Option<Self> {
        match fs_type {
            "tmpfs" => Some(Filesystem::Tmpfs),
            "ramfs" => Some(Filesystem::Ramfs),
            _ => None,
        }
    }

    fn used(self, path: &Path) -> Option<u64> {
        match self {
            Filesystem::Tmpfs => {
                let stat = nix::sys::statvfs::statvfs(path).ok()?;
                (stat.blocks() - stat.blocks_free()).checked_mul(stat.fragment_size())
            }
            Filesystem::Ramfs => {
                let mut inodes = HashSet::new();
                Some(
                    files_on(path)
                        .into_iter()
                        .filter(|file| inodes.insert(file.inode))
                        .map(|file| file.size)
                        .sum(),
                )
            }
        }
    }
}

fn mount_points() -> Option<Vec<(Filesystem, PathBuf)>> {
    let mut seen = HashSet::new();
    Some(
        Process::myself()
            .ok()?
            .mountinfo()
            .ok()?
            .into_iter()
            .filter(|mount| mount.root == "/")
            .filter_map(|mount| Some((Filesystem::of(&mount.fs_type)?, mount)))
            .filter(|(_, mount)| seen.insert(mount.majmin.clone()))
            .map(|(filesystem, mount)| (filesystem, mount.mount_point))
            .collect(),
    )
}

pub fn read() -> Option<Vec<MemoryMount>> {
    let mut found: Vec<MemoryMount> = mount_points()?
        .into_iter()
        .filter_map(|(filesystem, path)| {
            Some(MemoryMount {
                used: filesystem.used(&path)?,
                path,
            })
        })
        .collect();
    found.sort_by(|a, b| b.used.cmp(&a.used).then_with(|| a.path.cmp(&b.path)));
    Some(found)
}

pub fn total(mounts: &[MemoryMount]) -> u64 {
    mounts.iter().map(|mount| mount.used).sum()
}

struct MemoryFile {
    path: PathBuf,
    size: u64,
    inode: u64,
    links: u64,
}

fn files_on(root: &Path) -> Vec<MemoryFile> {
    let Ok(device) = root.symlink_metadata().map(|metadata| metadata.dev()) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            let Ok(metadata) = path.symlink_metadata() else {
                continue;
            };
            if metadata.dev() != device {
                continue;
            }
            if metadata.is_dir() {
                directories.push(path);
            } else if metadata.is_file() {
                found.push(MemoryFile {
                    path,
                    size: metadata.blocks() * STAT_BLOCK,
                    inode: metadata.ino(),
                    links: metadata.nlink(),
                });
            }
        }
    }
    found
}

#[derive(Debug)]
pub struct Deletion {
    pub deleted: Vec<DeletedFile>,
    pub failed: Vec<(PathBuf, io::Error)>,
}

fn delete_largest_until(
    mut files: Vec<MemoryFile>,
    used: u64,
    down_to: u64,
    mut remove: impl FnMut(&Path) -> io::Result<()>,
) -> Deletion {
    files.retain(|file| file.links == 1);
    files.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
    let mut left = used;
    let mut deletion = Deletion {
        deleted: Vec::new(),
        failed: Vec::new(),
    };
    for MemoryFile { path, size, .. } in files {
        if left <= down_to {
            break;
        }
        match remove(&path) {
            Ok(()) => {
                left = left.saturating_sub(size);
                deletion.deleted.push(DeletedFile { path, size });
            }
            Err(error) => deletion.failed.push((path, error)),
        }
    }
    deletion
}

pub fn delete_largest(down_to: u64) -> Option<Deletion> {
    let mounts = mount_points()?;
    let used = mounts
        .iter()
        .map(|(filesystem, path)| filesystem.used(path))
        .sum::<Option<u64>>()?;
    let files = mounts.iter().flat_map(|(_, path)| files_on(path)).collect();
    Some(delete_largest_until(files, used, down_to, |path| {
        fs::remove_file(path)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, size: u64, links: u64) -> MemoryFile {
        MemoryFile {
            path: path.into(),
            size,
            inode: size,
            links,
        }
    }

    fn deleted(deletion: &Deletion) -> Vec<&Path> {
        deletion
            .deleted
            .iter()
            .map(|file| file.path.as_path())
            .collect()
    }

    #[test]
    fn the_largest_files_are_deleted_until_the_target_is_reached() {
        let files = vec![
            file("/dev/shm/small", 1, 1),
            file("/tmp/large", 50, 1),
            file("/run/medium", 30, 1),
            file("/run/other", 20, 1),
        ];
        let deletion = delete_largest_until(files, 101, 30, |_| Ok(()));
        assert_eq!(
            deleted(&deletion),
            [Path::new("/tmp/large"), Path::new("/run/medium")]
        );
    }

    #[test]
    fn a_file_with_other_links_frees_nothing_and_is_kept() {
        let files = vec![file("/run/linked", 90, 2), file("/run/single", 10, 1)];
        let deletion = delete_largest_until(files, 100, 50, |_| Ok(()));
        assert_eq!(deleted(&deletion), [Path::new("/run/single")]);
    }

    #[test]
    fn a_file_that_cannot_be_deleted_is_reported_and_the_next_one_is_tried() {
        let files = vec![file("/run/busy", 60, 1), file("/run/next", 40, 1)];
        let deletion = delete_largest_until(files, 100, 50, |path| {
            if path == Path::new("/run/busy") {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                Ok(())
            }
        });
        assert_eq!(deleted(&deletion), [Path::new("/run/next")]);
        assert_eq!(deletion.failed[0].0, Path::new("/run/busy"));
    }

    #[test]
    fn nothing_is_deleted_below_the_target() {
        let deletion = delete_largest_until(vec![file("/run/a", 10, 1)], 10, 50, |_| Ok(()));
        assert!(deletion.deleted.is_empty());
    }
}
