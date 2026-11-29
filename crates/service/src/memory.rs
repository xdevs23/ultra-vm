use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Memory {
    pub total: i64,
    pub available: i64,
    pub free: i64,
}

impl Memory {
    pub fn read() -> Option<Self> {
        let text = fs::read_to_string("/proc/meminfo").ok()?;
        let total = kib(&text, "MemTotal:")? * 1024;
        let available = kib(&text, "MemAvailable:")? * 1024;
        let free = kib(&text, "MemFree:")? * 1024;
        (total > 0).then_some(Memory {
            total,
            available,
            free,
        })
    }

    pub fn used(&self) -> i64 {
        self.total - self.available
    }

    pub fn used_pct(&self) -> i64 {
        self.used() * 100 / self.total
    }
}

pub(crate) fn kib(text: &str, key: &str) -> Option<i64> {
    text.lines()
        .find_map(|line| line.strip_prefix(key))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}
