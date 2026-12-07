use procfs::process::{all_processes, Process};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::fmt;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Resident {
    pub pid: i32,
    pub binary: Option<PathBuf>,
    pub name: Option<String>,
    pub resident: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSummary {
    pub total_resident: u64,
    pub process_count: usize,
    pub largest: Resident,
}

impl fmt::Display for Resident {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (pid {}, {} MiB resident)",
            self.binary
                .as_deref()
                .map(|binary| binary.display().to_string())
                .or_else(|| self.name.clone())
                .unwrap_or_else(|| "a process".into()),
            self.pid,
            self.resident >> 20
        )
    }
}

pub fn largest(count: usize) -> Option<Vec<Resident>> {
    let page = procfs::page_size();
    let mut sized: Vec<(Process, u64)> = all_processes()
        .ok()?
        .flatten()
        .filter_map(|process| {
            let pages = process.statm().ok()?.resident;
            Some((process, pages * page))
        })
        .filter(|&(_, resident)| resident > 0)
        .collect();
    sized.sort_by_key(|&(ref process, resident)| (Reverse(resident), process.pid));
    Some(
        sized
            .into_iter()
            .take(count)
            .map(|(process, resident)| Resident {
                pid: process.pid,
                binary: process.exe().ok(),
                name: process.stat().ok().map(|stat| stat.comm),
                resident,
            })
            .collect(),
    )
}
