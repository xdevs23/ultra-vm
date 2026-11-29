use super::peer::Peer;
use crate::host;
use crate::mount;
use crate::name::Name;
use crate::proto::{Mode, Mounted, Served};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mount {
    Up,
    Down,
    Absent,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub path: String,
    pub mode: Option<Mode>,
    pub served: Option<bool>,
    pub mount: Mount,
}

pub struct Overview {
    pub shared: Vec<Line>,
    pub mounted: Vec<Line>,
    pub unknown: Vec<(String, String)>,
}

impl Overview {
    pub fn take(peer: &mut Peer, me: &str) -> Self {
        let name: &Name = peer.name;
        let mut unknown = Vec::new();
        let served = noted(
            &mut unknown,
            format!("what is served to {name} from here"),
            host::served(name),
        );
        let mounted_there = noted(
            &mut unknown,
            format!("what {name} has mounted"),
            peer.call("mounts", &me).map_err(|fault| fault.to_string()),
        );
        let exported = noted(
            &mut unknown,
            format!("what {name} serves"),
            peer.call("exports", name)
                .map_err(|fault| fault.to_string()),
        );
        let mounted_here = noted(
            &mut unknown,
            "what is mounted here".to_owned(),
            mount::mounts(name.as_str()),
        );
        Self {
            shared: lines(&served, &mounted_there),
            mounted: lines(&exported, &mounted_here),
            unknown,
        }
    }
}

fn noted<T>(
    unknown: &mut Vec<(String, String)>,
    what: String,
    result: Result<T, String>,
) -> Result<T, String> {
    if let Err(reason) = &result {
        unknown.push((what, reason.clone()));
    }
    result
}

fn lines(
    served: &Result<Vec<Served>, String>,
    mounted: &Result<Vec<Mounted>, String>,
) -> Vec<Line> {
    let mut lines: BTreeMap<&str, Line> = BTreeMap::new();
    let line = |path: &str| Line {
        path: path.to_owned(),
        mode: None,
        served: served.as_ref().ok().map(|_| false),
        mount: if mounted.is_ok() {
            Mount::Absent
        } else {
            Mount::Unknown
        },
    };
    for share in served.iter().flatten() {
        let entry = lines
            .entry(&share.path)
            .or_insert_with(|| line(&share.path));
        entry.mode = Some(share.mode);
        entry.served = Some(true);
    }
    for unit in mounted.iter().flatten() {
        lines
            .entry(&unit.path)
            .or_insert_with(|| line(&unit.path))
            .mount = if unit.mounted { Mount::Up } else { Mount::Down };
    }
    lines.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn served(path: &str) -> Served {
        Served {
            path: path.into(),
            mode: Mode::Rw,
        }
    }

    fn mounted(path: &str, up: bool) -> Mounted {
        Mounted {
            path: path.into(),
            mounted: up,
        }
    }

    #[test]
    fn a_path_shows_once_with_what_each_side_knows() {
        let lines = lines(
            &Ok(vec![served("/a"), served("/b")]),
            &Ok(vec![mounted("/a", true), mounted("/c", false)]),
        );
        let shown: Vec<_> = lines
            .iter()
            .map(|line| (line.path.as_str(), line.served, line.mount))
            .collect();
        assert_eq!(
            shown,
            [
                ("/a", Some(true), Mount::Up),
                ("/b", Some(true), Mount::Absent),
                ("/c", Some(false), Mount::Down),
            ]
        );
        assert_eq!(lines[2].mode, None);
    }

    #[test]
    fn a_side_that_cannot_be_asked_is_unknown_not_absent() {
        let unmounted = lines(&Ok(vec![served("/a")]), &Err("unreachable".into()));
        assert_eq!(unmounted[0].mount, Mount::Unknown);
        let unserved = lines(&Err("unreachable".into()), &Ok(vec![mounted("/a", true)]));
        assert_eq!(unserved[0].served, None);
    }
}
