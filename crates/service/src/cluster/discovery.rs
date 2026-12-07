use crate::peers;
use nix::errno::Errno;
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify, WatchDescriptor};
use std::collections::HashSet;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};

pub struct Sibling {
    pub vm_id: String,
    pub vm_dir: PathBuf,
}

pub fn siblings_to_dial(registry: &Path, own: &str) -> io::Result<Vec<Sibling>> {
    let mut found: Vec<Sibling> = peers::sessions(registry)?
        .into_iter()
        .filter(|entry| entry.id.as_str() > own)
        .map(|entry| Sibling {
            vm_id: entry.id,
            vm_dir: entry.vm_dir,
        })
        .collect();
    found.sort_by(|first, second| first.vm_id.cmp(&second.vm_id));
    Ok(found)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Noticed {
    pub siblings_changed: bool,
}

pub struct Watch {
    inotify: Inotify,
    registry: WatchDescriptor,
    vm_dirs: HashSet<WatchDescriptor>,
}

impl Watch {
    pub fn new(registry: &Path, lock: &Path) -> io::Result<Self> {
        let lock_dir = lock
            .parent()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)?;
        let registry = inotify.add_watch(
            registry,
            AddWatchFlags::IN_CREATE
                | AddWatchFlags::IN_CLOSE_WRITE
                | AddWatchFlags::IN_MOVED_TO
                | AddWatchFlags::IN_DELETE
                | AddWatchFlags::IN_MOVED_FROM,
        )?;
        inotify.add_watch(
            lock_dir,
            AddWatchFlags::IN_CLOSE_WRITE | AddWatchFlags::IN_CLOSE_NOWRITE,
        )?;
        Ok(Watch {
            inotify,
            registry,
            vm_dirs: HashSet::new(),
        })
    }

    pub fn watch_vm_dir(&mut self, vm_dir: &Path) -> io::Result<()> {
        let watched = self.inotify.add_watch(
            vm_dir,
            AddWatchFlags::IN_CREATE | AddWatchFlags::IN_MOVED_TO,
        )?;
        self.vm_dirs.insert(watched);
        Ok(())
    }

    pub fn read(&self) -> io::Result<Noticed> {
        let events = match self.inotify.read_events() {
            Ok(events) => events,
            Err(Errno::EAGAIN) => return Ok(Noticed::default()),
            Err(errno) => return Err(errno.into()),
        };
        Ok(Noticed {
            siblings_changed: events.iter().any(|event| {
                event.mask.contains(AddWatchFlags::IN_Q_OVERFLOW)
                    || event.wd == self.registry
                    || self.vm_dirs.contains(&event.wd)
            }),
        })
    }
}

impl AsFd for Watch {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.inotify.as_fd()
    }
}
