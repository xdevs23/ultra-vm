use crate::memory::{self, Memory};
use crate::pressure::{Resource, Stall};
use std::fs;

pub fn stalled_pct() -> Option<f64> {
    Stall::read(Resource::Memory).map(|stall| stall.some)
}

pub fn used_pct() -> Option<i64> {
    Memory::read().as_ref().map(Memory::used_pct)
}

pub fn processor_ticks(pid: u32) -> Option<u64> {
    let stat = procfs::process::Process::new(i32::try_from(pid).ok()?)
        .ok()?
        .stat()
        .ok()?;
    Some(stat.utime + stat.stime)
}

pub fn ticks_per_second() -> u64 {
    procfs::ticks_per_second()
}

pub fn resident_bytes(pid: u32) -> Option<i64> {
    let text = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    Some(memory::kib(&text, "VmRSS:")? * 1024)
}
