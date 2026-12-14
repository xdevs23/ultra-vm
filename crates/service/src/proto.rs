use crate::cpu::{Load, Usage};
use crate::memory::Memory;
use crate::pressure::Stall;
use crate::processes::{JobSummary, Resident};
use crate::space::{Space, SpaceVolume, Volume};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const GUEST_PORT: u32 = 1024;

#[derive(Debug, Serialize, Deserialize)]
pub enum Command {
    ReclaimMemory,
    Report(Report),
    CpuReport(CpuReport),
    Status(Box<Status>),
    InspectStoppable,
    StopLargestJob,
    RescueReport(RescueReport),
    Measure,
    StorageReport(StorageReport),
    Clean(Cleanup),
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    Pressure,
    High,
    Full,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub condition: Condition,
    pub host_total: i64,
    pub host_used: i64,
    pub host_available: i64,
    pub host_free: i64,
    pub stalled_pct: f64,
    pub vm_resident: Option<i64>,
    pub pressure_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CpuReport {
    pub vm_cores: f64,
    pub window_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RescueReport {
    pub stopped: Vec<Resident>,
    pub returned: i64,
    pub took_secs: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Urgency {
    Warn,
    AskToClean,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum StorageWarning {
    Disk {
        space: Space,
        urgency: Urgency,
        volume: Volume,
    },
    FilesInMemory {
        urgency: Urgency,
        used: u64,
        memory: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageReport {
    pub warnings: Vec<StorageWarning>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Cleanup {
    CollectGarbage {
        space: Space,
        volume: Volume,
        max: Option<u64>,
    },
    DeleteFilesInMemory {
        used: u64,
        memory: u64,
        down_to: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletedFile {
    pub path: PathBuf,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum CleanupOutcome {
    Collected {
        before: Option<Volume>,
        after: Option<Volume>,
        failed: Vec<CleanupFailure>,
    },
    Deleted {
        files: Vec<DeletedFile>,
        after: Option<u64>,
    },
    Failed {
        failure: CleanupFailure,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum CleanupFailure {
    Start {
        program: PathBuf,
        reason: String,
    },
    Exited {
        program: PathBuf,
        code: Option<i32>,
        said: String,
    },
    MountsUnreadable,
    StoreNotConfigured,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupReport {
    pub cleanup: Cleanup,
    pub outcome: CleanupOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuestUse {
    pub store: Option<Volume>,
    pub in_memory: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub memory: Memory,
    pub cpu: Option<Usage>,
    pub cores: Option<u32>,
    pub load: Option<Load>,
    pub pressure: Pressure,
    pub vm: VmShare,
    pub release: ReleaseState,
    pub disks: Vec<SpaceVolume>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pressure {
    pub cpu: Option<Stall>,
    pub memory: Option<Stall>,
    pub io: Option<Stall>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VmShare {
    pub resident: i64,
    pub memory: i64,
    pub ballooned: Option<i64>,
    pub rank: Option<Rank>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rank {
    pub position: usize,
    pub of: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseState {
    pub pending: Option<u64>,
    pub last: Option<Released>,
}

impl ReleaseState {
    pub fn is_new(&self, id: u64) -> bool {
        self.pending.is_none() && self.last.as_ref().is_none_or(|last| id > last.id)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Released {
    pub id: u64,
    pub before: i64,
    pub after: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Done,
    Failed(String),
    Release(u64),
    Stoppable(Option<JobSummary>),
    Stopped(Vec<Resident>),
    NothingToStop,
    Measured(GuestUse),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn released(id: u64) -> Option<Released> {
        Some(Released {
            id,
            before: 0,
            after: 0,
        })
    }

    #[test]
    fn a_request_is_new_until_it_is_taken_up() {
        assert!(ReleaseState::default().is_new(5));
        let pending = ReleaseState {
            pending: Some(5),
            last: None,
        };
        assert!(!pending.is_new(5));
        assert!(!pending.is_new(6));
        let done = ReleaseState {
            pending: None,
            last: released(5),
        };
        assert!(!done.is_new(5));
        assert!(done.is_new(6));
    }

    fn framed<T: Serialize + serde::de::DeserializeOwned>(value: &T) -> T {
        let mut bytes = Vec::new();
        vm_channel::frame::write_frame(&mut bytes, value).unwrap();
        vm_channel::frame::read_frame(&mut bytes.as_slice()).unwrap()
    }

    fn volume() -> Volume {
        Volume {
            path: "/nix/.rw-store".into(),
            size: 100,
            available: 4,
        }
    }

    #[test]
    fn a_cleanup_crosses_the_wire_unchanged() {
        let cleanups = [
            Cleanup::CollectGarbage {
                space: Space::Vm,
                volume: volume(),
                max: Some(2 << 30),
            },
            Cleanup::DeleteFilesInMemory {
                used: 26,
                memory: 100,
                down_to: 15,
            },
        ];
        for cleanup in cleanups {
            let Command::Clean(received) = framed(&Command::Clean(cleanup.clone())) else {
                panic!("the cleanup arrived as another command");
            };
            assert_eq!(received, cleanup);
        }
    }

    #[test]
    fn a_measurement_and_a_storage_report_cross_the_wire_unchanged() {
        let measured = GuestUse {
            store: Some(volume()),
            in_memory: Some(7),
        };
        let Reply::Measured(received) = framed(&Reply::Measured(measured.clone())) else {
            panic!("the measurement arrived as another reply");
        };
        assert_eq!(received, measured);
        let report = StorageReport {
            warnings: vec![
                StorageWarning::Disk {
                    space: Space::ImageAndProject,
                    urgency: Urgency::AskToClean,
                    volume: volume(),
                },
                StorageWarning::FilesInMemory {
                    urgency: Urgency::Warn,
                    used: 2,
                    memory: 100,
                },
            ],
        };
        let Command::StorageReport(received) = framed(&Command::StorageReport(report.clone()))
        else {
            panic!("the storage report arrived as another command");
        };
        assert_eq!(received, report);
    }

    #[test]
    fn a_shutdown_request_crosses_the_wire_unchanged() {
        assert!(matches!(framed(&Command::Shutdown), Command::Shutdown));
    }
}
